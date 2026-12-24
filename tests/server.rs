#![cfg(feature = "server")]

use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{mpsc, Arc, Barrier};
use std::time::Duration;
use tabularium::catalog::{self, ActionRecord};
use tabularium::server::config::Settings;
use tabularium::server::embedder::Embedder;
use tabularium::server::http::{self, AppState};
use tabularium::server::distillation;
use tabularium::server::intelligence;
use tabularium::server::store::{Filters, MemoryStore};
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
    let store = Arc::new(MemoryStore::open(&settings.db_path(), &settings.index_path(), 16, settings.concurrent_searches()).unwrap());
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
    let _store = MemoryStore::open(&db_path, &idx_path, 512, 1).unwrap();
    assert_eq!(std::fs::metadata(&data_dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn derived_caches_are_not_served_stale_after_tombstones() {
    let fx = fixture();
    let worker = ingest(&fx);
    let app = state(&fx, Arc::clone(&worker), "secret-tok");
    let (_, before) = get(&app, "/distilled/projects");
    assert_eq!(before["count"], 1);
    let deletes: Vec<String> = ["msg:1", "act:2", "msg:3"]
        .iter()
        .map(|chunk_id| json!({"op": "delete", "chunk_id": chunk_id, "deleted_seq": 0, "deleted_at": "2026-01-02T00:00:00Z"}).to_string())
        .collect();
    let dir = fx.settings.chunks_dir().join("gen-20260101T000000Z-000001/2026-01-01");
    std::fs::write(dir.join("chunks-00002.jsonl.zst"), zstd_compat::compress(deletes.join("\n").as_bytes(), 3).unwrap()).unwrap();
    let result = worker.ingest_once(true).unwrap();
    assert_eq!(result["tombstones"], 3);
    let (_, after) = get(&app, "/distilled/projects");
    assert_eq!(after["count"], 0);
}

#[test]
fn an_interrupted_backfill_resumes_after_the_last_finished_thread() {
    let fx = fixture();
    let mut records = Vec::new();
    for (index, thread) in ["thr-a", "thr-b", "thr-c"].iter().enumerate() {
        records.push(json!({"seq": index as i64 + 1, "chunk_id": format!("msg:{thread}"), "content_sha256": format!("h{index}"), "kind": "user_message",
            "thread_id": thread, "project_title": "DemoApp", "run_id": "run", "provider": "demo", "model": "demo-model",
            "text": format!("work on {thread}"), "created_at": "2026-01-01T10:00:00Z"}));
    }
    write_segment(&fx.settings, &records);
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    assert_eq!(intelligence::search_distilled(&fx.store, "", 10, "", "").unwrap().len(), 3);

    let side = rusqlite::Connection::open(fx.settings.db_path()).unwrap();
    side.execute_batch(
        "delete from thread_summaries; delete from distilled_fts;
         delete from meta where key = 'intelligence_max_seq';
         insert into meta values('intelligence_progress', '3:thr-b');",
    )
    .unwrap();
    let refreshed = intelligence::refresh_intelligence(&fx.store).unwrap();
    assert_eq!(refreshed["updated_threads"], 1);
    let cards = intelligence::search_distilled(&fx.store, "", 10, "", "").unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["thread_id"], "thr-c");
    let progress: Option<String> = side.query_row("select value from meta where key='intelligence_progress'", [], |r| r.get(0)).ok();
    assert_eq!(progress, None);
    let watermark: String = side.query_row("select value from meta where key='intelligence_max_seq'", [], |r| r.get(0)).unwrap();
    assert_eq!(watermark, "3");
}

fn chunk(seq: i64, kind: &str, thread: &str, project: &str, created_at: &str, text: &str) -> Value {
    json!({"seq": seq, "chunk_id": format!("chunk:{seq}"), "content_sha256": format!("h{seq}"), "kind": kind,
           "thread_id": thread, "project_title": project, "run_id": "run-1", "provider": "demo", "model": "demo-model",
           "text": text, "created_at": created_at})
}

fn with_files(mut record: Value, paths: &[&str]) -> Value {
    record["file_paths"] = json!(paths);
    record
}

fn with_status(mut record: Value, status: &str) -> Value {
    record["status"] = json!(status);
    record
}

fn write_numbered_segment(settings: &Settings, number: usize, records: &[Value]) {
    let dir = settings.chunks_dir().join(format!("gen-20260101T000000Z-000001/2026-02-{number:02}"));
    std::fs::create_dir_all(&dir).unwrap();
    let body: String = records.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("\n");
    std::fs::write(dir.join(format!("chunks-{number:05}.jsonl.zst")), zstd_compat::compress(body.as_bytes(), 3).unwrap()).unwrap();
}

fn two_project_records() -> Vec<Value> {
    vec![
        chunk(1, "user_message", "alpha-old", "Alpha", "2025-12-01T09:00:00Z", "Plan the legacy importer cleanup"),
        chunk(2, "assistant_message", "alpha-old", "Alpha", "2025-12-01T09:05:00Z", "Done. Verified: legacy importer removed from the build."),
        chunk(10, "user_message", "alpha-1", "Alpha", "2026-01-10T09:00:00Z", "Investigate the flaky sync worker"),
        chunk(11, "user_message", "alpha-1", "Alpha", "2026-01-10T09:01:00Z", "1. Keep the retry loop. 2. Drop the cache layer."),
        chunk(
            12,
            "assistant_message",
            "alpha-1",
            "Alpha",
            "2026-01-10T09:02:00Z",
            "A fixed sleep didn't work and still failed under load. Next step: add jitter to the backoff.",
        ),
        with_files(chunk(13, "file_change", "alpha-1", "Alpha", "2026-01-10T09:03:00Z", "[file_change] edit src/worker.rs"), &["src/worker.rs"]),
        with_files(
            chunk(14, "file_change", "alpha-1", "Alpha", "2026-01-10T09:03:30Z", "[file_change] edit src/worker.rs and src/retry.rs"),
            &["src/worker.rs", "src/retry.rs"],
        ),
        chunk(15, "assistant_message", "alpha-1", "Alpha", "2026-01-10T09:04:00Z", "Done. Verified: the retry loop now backs off with jitter."),
        with_status(
            chunk(
                16,
                "command_execution",
                "alpha-1",
                "Alpha",
                "2026-01-10T09:05:00Z",
                "[command_execution] (completed)\nInput: cargo test --locked\nOutput: running 12 tests\ntest result: ok. 12 passed; 0 failed",
            ),
            "completed",
        ),
        chunk(17, "assistant_message", "alpha-1", "Alpha", "2026-01-10T09:06:00Z", "Готово: документация обновлена и описывает новый backoff."),
        with_status(
            chunk(
                18,
                "command_execution",
                "alpha-1",
                "Alpha",
                "2026-01-10T09:07:00Z",
                "[command_execution] (failed)\nInput: cargo clippy --all-targets\nOutput: error[E0599]: no method named foo",
            ),
            "failed",
        ),
        chunk(19, "user_message", "alpha-1", "Alpha", "2026-01-10T09:08:00Z", "Add a changelog entry for the jitter change"),
        chunk(30, "user_message", "beta-1", "Beta", "2026-01-10T10:00:00Z", "Investigate the sync worker retry loop for Beta"),
        chunk(31, "assistant_message", "beta-1", "Beta", "2026-01-10T10:01:00Z", "Done. Verified: beta retry loop reviewed and left unchanged."),
    ]
}

fn two_project_app() -> (Fixture, Arc<SyncWorker>, AppState) {
    let fx = fixture();
    write_numbered_segment(&fx.settings, 1, &two_project_records());
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let app = state(&fx, Arc::clone(&worker), "secret-tok");
    (fx, worker, app)
}

fn item_with<'a>(items: &'a Value, needle: &str) -> &'a Value {
    items
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["text"].as_str().unwrap().contains(needle))
        .unwrap_or_else(|| panic!("no item containing {needle:?} in {items}"))
}

#[test]
fn resume_reports_decisions_open_and_completed_with_evidence_levels() {
    let (_fx, _worker, app) = two_project_app();
    let (status, resume) = post(&app, "/resume", json!({"project": "Alpha"}));
    assert_eq!(status, 200);
    assert_eq!(resume["project"], "Alpha");
    assert!(resume["since_seq"].is_null());
    assert_eq!(resume["next_seq"], 19);
    assert!(resume["indexed_at"].is_string());

    let decisions = resume["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["evidence"], "owner_stated");
    assert_eq!(decisions[0]["seq"], 11);
    assert_eq!(decisions[0]["thread_id"], "alpha-1");
    assert_eq!(decisions[0]["ts"], "2026-01-10T09:01:00Z");
    assert!(decisions[0]["text"].as_str().unwrap().contains("Keep the retry loop"));

    let completed = resume["completed"].as_array().unwrap();
    assert_eq!(completed.len(), 2, "the claim outside the 48 h window must not appear: {completed:?}");
    assert_eq!(completed[0]["seq"], 15);
    assert_eq!(completed[0]["evidence"], "verified_by_check");
    assert_eq!(completed[1]["seq"], 17);
    assert_eq!(completed[1]["evidence"], "agent_reported");

    let open = &resume["open"];
    assert_eq!(item_with(open, "add jitter")["evidence"], "agent_reported");
    let failing = item_with(open, "cargo clippy");
    assert_eq!(failing["evidence"], "verified_by_check");
    assert_eq!(failing["seq"], 18);
    let unanswered = item_with(open, "changelog entry");
    assert_eq!(unanswered["evidence"], "owner_stated");
    assert_eq!(unanswered["seq"], 19);

    let failed = resume["failed_approaches"].as_array().unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["evidence"], "agent_reported");
    assert!(failed[0]["text"].as_str().unwrap().contains("didn't work"));

    assert_eq!(resume["changed_files"], json!([{"path": "src/worker.rs", "count": 2}, {"path": "src/retry.rs", "count": 1}]));
    let threads = resume["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0]["thread_id"], "alpha-1");
    assert_eq!(threads[0]["last_seq"], 19);
    assert!(threads[0]["title"].as_str().unwrap().contains("flaky sync"));

    let text = resume.to_string().to_lowercase();
    assert!(!text.contains("beta"), "other projects must not leak into resume: {text}");
}

#[test]
fn resume_without_a_claim_followed_by_a_passing_check_never_claims_verification() {
    let (_fx, _worker, app) = two_project_app();
    let (_, resume) = post(&app, "/resume", json!({"project": "Beta"}));
    let completed = resume["completed"].as_array().unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0]["evidence"], "agent_reported");
    let (_, everything) = post(&app, "/resume", json!({"project": "Alpha", "since_seq": 0}));
    let legacy_claim = item_with(&everything["completed"], "legacy importer removed");
    assert_eq!(legacy_claim["evidence"], "agent_reported");
    assert_eq!(legacy_claim["thread_id"], "alpha-old");
}

#[test]
fn resume_since_seq_and_next_seq_round_trip_incrementally() {
    let (fx, worker, app) = two_project_app();
    let (_, first) = post(&app, "/resume", json!({"project": "Alpha"}));
    let cursor = first["next_seq"].as_i64().unwrap();
    assert_eq!(cursor, 19);

    let (_, quiet) = post(&app, "/resume", json!({"project": "Alpha", "since_seq": cursor}));
    for key in ["decisions", "completed", "open", "failed_approaches", "changed_files", "threads"] {
        assert_eq!(quiet[key], json!([]), "{key} must be empty when nothing is new");
    }
    assert_eq!(quiet["since_seq"], cursor);
    assert_eq!(quiet["next_seq"], cursor);

    let (_, mid) = post(&app, "/resume", json!({"project": "Alpha", "since_seq": 16}));
    assert_eq!(mid["completed"].as_array().unwrap().len(), 1);
    assert_eq!(mid["completed"][0]["seq"], 17);
    assert_eq!(mid["decisions"], json!([]));

    write_numbered_segment(
        &fx.settings,
        2,
        &[
            chunk(40, "assistant_message", "alpha-2", "Alpha", "2026-01-11T08:00:00Z", "Done. Verified: jitter shipped to the staging worker."),
            chunk(41, "assistant_message", "beta-1", "Beta", "2026-01-11T08:01:00Z", "Done. Verified: beta follow-up merged."),
        ],
    );
    worker.ingest_once(true).unwrap();
    let (_, next) = post(&app, "/resume", json!({"project": "Alpha", "since_seq": cursor}));
    assert_eq!(next["completed"].as_array().unwrap().len(), 1);
    assert_eq!(next["completed"][0]["seq"], 40);
    assert_eq!(next["completed"][0]["thread_id"], "alpha-2");
    assert_eq!(next["next_seq"], 40, "cursor must ignore other projects");
    assert_eq!(next["threads"][0]["thread_id"], "alpha-2");

    let (_, after) = post(&app, "/resume", json!({"project": "Alpha", "since_seq": next["next_seq"]}));
    assert_eq!(after["completed"], json!([]));
    assert_eq!(after["next_seq"], 40);
}

#[test]
fn resume_thread_filter_and_input_validation() {
    let (_fx, _worker, app) = two_project_app();
    let (_, old_thread) = post(&app, "/resume", json!({"project": "Alpha", "since_seq": 0, "thread_id": "alpha-old"}));
    assert_eq!(old_thread["completed"].as_array().unwrap().len(), 1);
    assert_eq!(old_thread["decisions"], json!([]));
    assert_eq!(old_thread["threads"].as_array().unwrap().len(), 1);

    assert_eq!(post(&app, "/resume", json!({})).0, 400);
    assert_eq!(post(&app, "/resume", json!({"project": "Alpha", "since_seq": -1})).0, 400);
    assert_eq!(post(&app, "/resume", json!({"project": "Alpha", "limit": "many"})).0, 400);
    let (status, unknown) = post(&app, "/resume", json!({"project": "Nowhere"}));
    assert_eq!(status, 200);
    assert_eq!(unknown["completed"], json!([]));
    assert_eq!(unknown["next_seq"], 0);
}

#[test]
fn resume_never_exceeds_max_bytes_and_keeps_the_newest_items() {
    let fx = fixture();
    let mut records = Vec::new();
    for index in 0..60 {
        records.push(chunk(
            100 + index,
            "assistant_message",
            "alpha-busy",
            "Alpha",
            &format!("2026-01-10T09:{:02}:00Z", index % 60),
            &format!("Done. Verified: milestone {index} finished and documented with a long explanation that fills the byte budget quickly."),
        ));
    }
    write_numbered_segment(&fx.settings, 1, &records);
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let app = state(&fx, worker, "secret-tok");

    for max_bytes in [600usize, 900, 1500, 3000] {
        let (status, resume) = post(&app, "/resume", json!({"project": "Alpha", "limit": 50, "max_bytes": max_bytes}));
        assert_eq!(status, 200);
        let size = serde_json::to_string(&resume).unwrap().len();
        assert!(size <= max_bytes, "max_bytes {max_bytes} exceeded: {size} bytes");
        assert_eq!(resume["truncated"], true, "max_bytes {max_bytes} must report truncation");
        let kept = resume["completed"].as_array().unwrap().len() as i64;
        assert_eq!(resume["omitted"]["completed"], 60 - kept, "omitted must be recomputed after the byte cap: {resume}");
        if let Some(last) = resume["completed"].as_array().and_then(|items| items.last()) {
            assert_eq!(last["seq"], 159, "the newest item survives truncation");
        }
    }
    let (_, generous) = post(&app, "/resume", json!({"project": "Alpha", "limit": 5, "max_bytes": 32000}));
    assert_eq!(generous["completed"].as_array().unwrap().len(), 5);
    assert_eq!(generous["truncated"], true, "items beyond the limit are reported as omitted");
    assert_eq!(generous["omitted"]["completed"], 55);
}

#[test]
fn brief_default_scope_never_mixes_projects() {
    let (_fx, _worker, app) = two_project_app();
    let (status, brief) = post(&app, "/brief", json!({"project": "Alpha", "query": "retry loop"}));
    assert_eq!(status, 200);
    assert_eq!(brief["scope"], "project");
    assert!(brief.get("scope_widened").is_none());
    let hits = brief["hits"].as_array().unwrap();
    assert!(!hits.is_empty());
    for hit in hits {
        assert_eq!(hit["project"], "Alpha");
    }

    let (_, beta) = post(&app, "/brief", json!({"project": "Beta", "query": "retry loop"}));
    for hit in beta["hits"].as_array().unwrap() {
        assert_eq!(hit["project"], "Beta");
    }

    let (_, unknown) = post(&app, "/brief", json!({"project": "Nowhere", "query": "retry loop"}));
    assert!(unknown.get("hits").is_none_or(|hits| hits.as_array().unwrap().is_empty()));
    assert!(unknown.get("scope_widened").is_none());
    assert_eq!(unknown["scope"], "project");
}

#[test]
fn brief_query_is_optional_with_a_project() {
    let (_fx, _worker, app) = two_project_app();
    let (status, brief) = post(&app, "/brief", json!({"project": "Alpha"}));
    assert_eq!(status, 200);
    for hit in brief["hits"].as_array().unwrap() {
        assert_eq!(hit["project"], "Alpha");
    }
}

#[test]
fn brief_widening_is_explicit_and_every_hit_names_its_project() {
    let (_fx, _worker, app) = two_project_app();
    let (status, widened) = post(&app, "/brief", json!({"project": "Nowhere", "query": "retry loop", "scope": "project_then_global"}));
    assert_eq!(status, 200);
    assert_eq!(widened["scope"], "project_then_global");
    assert_eq!(widened["scope_widened"], true);
    let hits = widened["hits"].as_array().unwrap();
    assert!(!hits.is_empty());
    for hit in hits {
        assert!(matches!(hit["project"].as_str(), Some("Alpha" | "Beta")), "hit lacks a project: {hit}");
    }

    let (_, stays_inside) = post(&app, "/brief", json!({"project": "Alpha", "query": "retry loop", "scope": "project_then_global"}));
    assert!(stays_inside.get("scope_widened").is_none());
    for hit in stays_inside["hits"].as_array().unwrap() {
        assert_eq!(hit["project"], "Alpha");
    }

    let (_, global) = post(&app, "/brief", json!({"project": "Alpha", "query": "retry loop", "scope": "global"}));
    assert_eq!(global["scope"], "global");
    for hit in global["hits"].as_array().unwrap() {
        assert!(hit.get("project").is_some());
    }
    let (_, query_only) = post(&app, "/brief", json!({"query": "retry loop"}));
    assert_eq!(query_only["scope"], "global");

    assert_eq!(post(&app, "/brief", json!({"project": "Alpha", "scope": "everywhere"})).0, 400);
    assert_eq!(post(&app, "/brief", json!({"query": "retry loop", "scope": "project"})).0, 400);
}

#[test]
fn brief_max_bytes_is_a_hard_cap() {
    let (_fx, _worker, app) = two_project_app();
    let long_query = "retry loop backoff ".repeat(150);
    for max_bytes in [400usize, 500, 1000] {
        let (status, brief) = post(&app, "/brief", json!({"project": "Alpha", "query": long_query, "max_bytes": max_bytes}));
        assert_eq!(status, 200);
        let size = serde_json::to_string(&brief).unwrap().len();
        assert!(size <= max_bytes, "max_bytes {max_bytes} exceeded: {size} bytes");
        assert_eq!(brief["truncated"], true);
    }
    let (_, roomy) = post(&app, "/brief", json!({"project": "Alpha", "query": "retry loop", "max_bytes": 4000}));
    assert!(roomy.get("truncated").is_none());
}

#[test]
fn thread_tail_and_around_seq_windows() {
    let (_fx, _worker, app) = two_project_app();
    let seqs = |body: &Value| -> Vec<i64> { body["chunks"].as_array().unwrap().iter().map(|c| c["seq"].as_i64().unwrap()).collect() };

    let (_, head) = get(&app, "/thread/alpha-1?limit=3");
    assert_eq!(seqs(&head), [10, 11, 12]);
    assert!(head.get("window").is_none());

    let (_, tail) = get(&app, "/thread/alpha-1?limit=3&tail=1");
    assert_eq!(seqs(&tail), [17, 18, 19]);
    assert_eq!(tail["window"], "tail");

    let (_, around) = get(&app, "/thread/alpha-1?limit=5&around_seq=14");
    assert_eq!(seqs(&around), [12, 13, 14, 15, 16]);
    assert_eq!(around["window"], "around_seq");

    let (_, at_start) = get(&app, "/thread/alpha-1?limit=5&around_seq=10");
    assert_eq!(seqs(&at_start), [10, 11, 12]);

    let (_, messages_only) = get(&app, "/thread/alpha-1?limit=3&around_seq=13&messages_only=1");
    assert_eq!(seqs(&messages_only), [11, 12, 15]);

    let (_, compact_around) = get(&app, "/thread/alpha-1?limit=3&around_seq=14&compact=1");
    assert_eq!(compact_around["chunks"][1]["seq"], 14);
    assert_eq!(compact_around["window"], "around_seq");

    assert_eq!(get(&app, "/thread/alpha-1?tail=1&around_seq=14").0, 400);
    assert_eq!(get(&app, "/thread/alpha-1?around_seq=abc").0, 400);
}

#[test]
fn mcp_tools_reach_the_server_end_to_end() {
    use tabularium::mcp;
    std::env::set_var("TABULARIUM_TOKEN", "secret-tok");
    let (_fx, _worker, app) = two_project_app();
    let (server, _threads) = http::serve(Arc::new(app), "127.0.0.1:0", 2).unwrap();
    let url = format!("http://127.0.0.1:{}", server.server_addr().to_ip().unwrap().port());
    let call = |name: &str, args: Value| -> Value {
        let result = mcp::call_tool_at(&url, name, args.as_object().unwrap()).unwrap();
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    let resume = call("memory_resume", json!({"project": "Alpha"}));
    assert_eq!(resume["next_seq"], 19);
    assert_eq!(resume["completed"][0]["evidence"], "verified_by_check");
    let incremental = call("memory_resume", json!({"project": "Alpha", "since_seq": 19}));
    assert_eq!(incremental["completed"], json!([]));

    let brief = call("memory_brief", json!({"project": "Alpha"}));
    assert_eq!(brief["scope"], "project");
    for hit in brief["hits"].as_array().unwrap() {
        assert_eq!(hit["project"], "Alpha");
    }

    let tail = call("memory_thread", json!({"thread_id": "alpha-1", "tail": true, "limit": 2, "messages_only": false}));
    assert_eq!(tail["window"], "tail");
    assert_eq!(tail["chunks"].as_array().unwrap().len(), 2);
    assert_eq!(tail["chunks"][1]["seq"], 19);
    let around = call("memory_thread", json!({"thread_id": "alpha-1", "around_seq": 14, "limit": 3, "messages_only": false}));
    assert_eq!(around["chunks"][1]["seq"], 14);

    server.unblock();
}

fn command_chunk(seq: i64, thread: &str, project: &str, created_at: &str, command: &str, status: &str, output: &str) -> Value {
    with_status(
        chunk(
            seq,
            "command_execution",
            thread,
            project,
            created_at,
            &format!("[command_execution] ({status})\nInput: {command}\nOutput: {output}"),
        ),
        status,
    )
}

fn project_app(records: Vec<Value>) -> (Fixture, Arc<SyncWorker>, AppState) {
    let fx = fixture();
    write_numbered_segment(&fx.settings, 1, &records);
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let app = state(&fx, Arc::clone(&worker), "secret-tok");
    (fx, worker, app)
}

fn claim_then_check(index: i64, command: &str, status: &str, output: &str) -> Vec<Value> {
    let thread = format!("case-{index}");
    let base = 1000 + index * 10;
    vec![
        chunk(base, "assistant_message", &thread, "Gamma", "2026-02-01T10:00:00Z", &format!("Done. Verified: case {index} is finished and documented.")),
        command_chunk(base + 1, &thread, "Gamma", "2026-02-01T10:01:00Z", command, status, output),
    ]
}

fn evidence_of_case(resume: &Value, index: i64) -> String {
    item_with(&resume["completed"], &format!("case {index} is finished"))["evidence"].as_str().unwrap().to_string()
}

#[test]
fn resume_verified_by_check_requires_a_real_passing_check_command() {
    let cases: Vec<(&str, &str, &str, &str)> = vec![
        ("rg \"cargo test\" README.md", "completed", "README.md:1: run cargo test before release", "agent_reported"),
        ("tsc --noEmit", "completed", "src/a.ts(3,1): error TS2322: Type 'string' is not assignable to type 'number'.", "agent_reported"),
        ("go test ./...", "completed", "--- FAIL: TestParse (0.00s)\nFAIL\texample.com/pkg\t0.012s", "agent_reported"),
        ("mypy src", "completed", "src/a.py:3: error: Incompatible types in assignment\nFound 1 error in 1 file", "agent_reported"),
        ("ruff check .", "completed", "src/a.py:1:1: F401 unused import\nFound 2 errors.", "agent_reported"),
        ("cargo test --locked", "completed", "running 40 tests\ntest a ... ok\n... [+9000 chars]", "agent_reported"),
        ("cargo test --locked", "completed", "running 0 tests", "agent_reported"),
        ("cargo test --locked", "completed", "test result: FAILED. 3 passed; 1 failed", "agent_reported"),
        ("cargo test --locked", "failed", "running 3 tests\ntest result: ok. 3 passed; 0 failed", "agent_reported"),
        ("cd /repo && FOO=1 nice -n 10 cargo test --locked 2>&1 | tail -5", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed", "agent_reported"),
        ("set -o pipefail; cd /repo && FOO=1 nice -n 10 cargo test --locked 2>&1 | tail -5", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed", "agent_reported"),
        ("cd /repo && FOO=1 nice -n 10 cargo test --locked > build.log 2>&1", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed", "agent_reported"),
        ("cd repo && RUST_LOG=1 nice -n 10 cargo test --locked", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed", "verified_by_check"),
        ("bash -lc \"cd /repo && cargo clippy --all-targets -- -D warnings\"", "completed", "    Finished `dev` profile in 3.2s", "agent_reported"),
        ("cd repo && cargo clippy --all-targets -- -D warnings", "completed", "    Finished `dev` profile in 3.2s", "verified_by_check"),
        ("python3 -m pytest -q", "completed", "3 passed in 0.12s", "verified_by_check"),
        ("go vet ./...", "completed", "exit code 0", "agent_reported"),
        ("go vet ./...", "completed", "Command exited with code 0.\n\nNo output from the command.", "agent_reported"),
        ("ruff check .", "completed", "Command exited with code 0.\n\nNo output from the command.", "verified_by_check"),
        ("tsc --noEmit", "completed", "", "agent_reported"),
        ("npm run test", "completed", "Tests: 3 passed, 3 total", "agent_reported"),
        ("npm run test", "completed", "Command exited with code 0.\n\nCommand output:\nTests: 3 passed, 3 total", "agent_reported"),
    ];
    let mut records = Vec::new();
    for (index, (command, status, output, _)) in cases.iter().enumerate() {
        records.extend(claim_then_check(index as i64, command, status, output));
    }
    let (_fx, _worker, app) = project_app(records);
    let (status, resume) = post(&app, "/resume", json!({"project": "Gamma", "limit": 50, "max_bytes": 32000}));
    assert_eq!(status, 200);
    for (index, (command, _, _, expected)) in cases.iter().enumerate() {
        assert_eq!(evidence_of_case(&resume, index as i64), *expected, "case {index}: {command}");
    }
}

#[test]
fn a_claim_followed_by_a_passing_check_and_any_hidden_check_spelling_is_agent_reported() {
    let passing = "running 3 tests\ntest result: ok. 3 passed; 0 failed";
    let hidden: Vec<(&str, &str, &str)> = vec![
        ("cargo --color always --locked --offline --frozen test", "completed", "FAILED"),
        ("cargo -q -v -v --locked --offline test", "failed", "FAILED"),
        ("make -C sub -j 4 -f Makefile.ci test", "completed", "FAILED"),
        ("npm --prefix /a --registry https://x --loglevel info test", "completed", "FAILED"),
        ("ruff --config ruff.toml --cache-dir /tmp/c --no-fix check .", "completed", "FAILED"),
        ("bash -c $'echo ok\ncargo test'", "completed", "FAILED"),
        ("bash -c $'cd svc\npytest'", "completed", "FAILED"),
        ("{\"command\":123,\"cmd\":\"echo ok\\ncargo test\"}", "completed", "FAILED"),
        ("{\"command\":123,\"cmd\":\"cd svc && \\tpytest\"}", "completed", "FAILED"),
        ("py\\\ntest", "completed", "FAILED"),
        ("cargo te\\\nst", "completed", "FAILED"),
        ("go te\\\nst ./...", "completed", "FAILED"),
        ("t\\\nsc --noEmit", "completed", "FAILED"),
        ("my\\\npy src", "completed", "FAILED"),
        ("ru\\\nff check .", "completed", "FAILED"),
        ("pytest-3", "completed", "FAILED"),
        ("pytest-3.12", "completed", "FAILED"),
        ("cargo.exe test", "completed", "FAILED"),
        ("go1.22 test ./...", "completed", "FAILED"),
        ("py$''test", "completed", "FAILED"),
        ("c$''argo test", "completed", "FAILED"),
        ("echo '\nOutput: x' && cargo test --all-features", "failed", "FAILED"),
        ("cat <<'EOF' > /tmp/note\nOutput: fake\nEOF\ncargo test --all-features", "failed", "FAILED"),
    ];
    let mut records = Vec::new();
    for (index, (command, status, output)) in hidden.iter().enumerate() {
        let thread = format!("case-{index}");
        let base = 1000 + index as i64 * 10;
        records.push(chunk(base, "assistant_message", &thread, "Gamma", "2026-02-01T10:00:00Z", &format!("Done. Verified: case {index} is finished and documented.")));
        records.push(command_chunk(base + 1, &thread, "Gamma", "2026-02-01T10:01:00Z", "cargo test --locked", "completed", passing));
        records.push(command_chunk(base + 2, &thread, "Gamma", "2026-02-01T10:02:00Z", command, status, output));
    }
    let control = hidden.len() as i64;
    records.push(chunk(5000, "assistant_message", "control", "Gamma", "2026-02-01T10:00:00Z", &format!("Done. Verified: case {control} is finished and documented.")));
    records.push(command_chunk(5001, "control", "Gamma", "2026-02-01T10:01:00Z", "cargo test --locked", "completed", passing));
    records.push(command_chunk(5002, "control", "Gamma", "2026-02-01T10:02:00Z", "git status", "completed", "On branch main"));
    let (_fx, _worker, app) = project_app(records);
    let (status, resume) = post(&app, "/resume", json!({"project": "Gamma", "limit": 100, "max_bytes": 64000}));
    assert_eq!(status, 200);
    for (index, (command, _, _)) in hidden.iter().enumerate() {
        assert_eq!(evidence_of_case(&resume, index as i64), "agent_reported", "case {index}: {command}");
    }
    assert_eq!(evidence_of_case(&resume, control), "verified_by_check");
}

#[test]
fn ordinary_follow_up_commands_after_a_passing_check_keep_a_claim_verified_by_check() {
    let passing = "running 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
    let follow_ups = [
        ("git status", "On branch main\nChanges not staged for commit:\n\tmodified:   Cargo.toml\n\tmodified:   Cargo.lock\n\tmodified:   tests/api.rs"),
        ("git commit -m \"update its config and results cleanly\"", "[main 1a2b3c4] update its config and results cleanly\n 2 files changed"),
        ("git diff --stat", " Cargo.toml   | 2 +-\n src/lib.rs   | 4 ++--\n 2 files changed"),
        ("ls", "Cargo.toml\nREADME.md\nsrc\ntests"),
        (
            "git status",
            "On branch main\n\tmodified:   Cargo.toml\n\tmodified:   src/check_evidence.rs\n\tmodified:   main_test.go\n\tmodified:   pnpm-lock.yaml\n\tmodified:   src/app.test.ts",
        ),
        ("git commit -m \"make check stricter\"", "[main 5d6e7f8] make check stricter\n 1 file changed"),
        ("git log --oneline -3", "1a2b3c4 bump cargo deps\n5d6e7f8 run pytest in ci\n9a8b7c6 init"),
        ("ls", "Cargo.toml\nbuild.rs\npytest.ini"),
        ("git add app.py test_app.py", ""),
        ("cat Cargo.toml", "[package]\nname = \"demo\""),
        ("rg -n todo src", "src/lib.rs:3:// todo cargo test"),
        ("echo done", "done"),
    ];
    let mut records = Vec::new();
    for (index, (command, output)) in follow_ups.iter().enumerate() {
        let thread = format!("ordinary-{index}");
        let base = 7000 + index as i64 * 10;
        records.push(chunk(base, "assistant_message", &thread, "Gamma", "2026-02-01T10:00:00Z", &format!("Done. Verified: case {index} is finished and documented.")));
        records.push(command_chunk(base + 1, &thread, "Gamma", "2026-02-01T10:01:00Z", "cargo test --locked", "completed", passing));
        records.push(command_chunk(base + 2, &thread, "Gamma", "2026-02-01T10:02:00Z", command, "completed", output));
    }
    let (_fx, _worker, app) = project_app(records);
    let (status, resume) = post(&app, "/resume", json!({"project": "Gamma", "limit": 100, "max_bytes": 64000}));
    assert_eq!(status, 200);
    for (index, (command, _)) in follow_ups.iter().enumerate() {
        assert_eq!(evidence_of_case(&resume, index as i64), "verified_by_check", "case {index}: {command}");
    }
}

#[test]
fn a_follow_up_outside_the_allowlist_after_a_passing_check_is_agent_reported() {
    let passing = "running 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
    let follow_ups: Vec<(&str, &str, &str)> = vec![
        ("make tests", "failed", "make: *** [tests] Error 2"),
        ("make tests", "completed", "ok"),
        ("npm run tests", "completed", "Tests: 3 passed, 3 total"),
        ("pnpm --silent typecheck", "completed", ""),
        ("\\ruff check .", "completed", "Command exited with code 1.\n\nCommand output:\nsrc/a.py:1:1: F401 unused import"),
        ("\\tsc --noEmit", "completed", "src/a.ts(3,1): error TS2322: bad"),
        (".\\node_modules\\.bin\\jest", "completed", "Tests: 1 failed, 2 passed"),
        ("pytest3 -q", "completed", "1 failed, 2 passed in 0.10s"),
        ("bash -c'cargo test'", "completed", "FAILED"),
        ("cargo fmt", "completed", ""),
        ("sed -i 's/a/b/' src/lib.rs", "completed", ""),
        ("git -c core.hooksPath=x commit -m x", "completed", "[main 1a2b3c4] x"),
        ("rg --pre ./x foo", "completed", "src/lib.rs:1:foo"),
        ("git status; cargo test", "completed", "FAILED"),
        (r#"{"command":"git status","unknownKey":"x"}"#, "completed", "On branch main"),
        (r#"{"command":"git status","env":{"GIT_EXTERNAL_DIFF":"./x"}}"#, "completed", "On branch main"),
        ("git status", "failed", "fatal: not a git repository"),
        ("git status", "cancelled", ""),
        ("git commit -m \"a && b\"", "completed", "[main 1a2b3c4] a && b"),
    ];
    let mut records = Vec::new();
    for (index, (command, status, output)) in follow_ups.iter().enumerate() {
        let thread = format!("outside-{index}");
        let base = 8000 + index as i64 * 10;
        records.push(chunk(base, "assistant_message", &thread, "Gamma", "2026-02-01T10:00:00Z", &format!("Done. Verified: case {index} is finished and documented.")));
        records.push(command_chunk(base + 1, &thread, "Gamma", "2026-02-01T10:01:00Z", "cargo test --locked", "completed", passing));
        records.push(command_chunk(base + 2, &thread, "Gamma", "2026-02-01T10:02:00Z", command, status, output));
    }
    let (_fx, _worker, app) = project_app(records);
    let (status, resume) = post(&app, "/resume", json!({"project": "Gamma", "limit": 100, "max_bytes": 64000}));
    assert_eq!(status, 200);
    for (index, (command, status, _)) in follow_ups.iter().enumerate() {
        assert_eq!(evidence_of_case(&resume, index as i64), "agent_reported", "case {index}: {command} ({status})");
    }
}

#[test]
fn a_claim_without_a_passing_plain_check_is_agent_reported_even_when_every_command_is_inert() {
    let records = vec![
        chunk(10, "assistant_message", "inert-only", "Gamma", "2026-02-01T10:00:00Z", "Done. Verified: case 0 is finished and documented."),
        command_chunk(11, "inert-only", "Gamma", "2026-02-01T10:01:00Z", "git status", "completed", "On branch main"),
        command_chunk(12, "inert-only", "Gamma", "2026-02-01T10:02:00Z", "git add app.py", "completed", ""),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Gamma"}));
    assert_eq!(evidence_of_case(&resume, 0), "agent_reported");
}

fn action_text(status: &str, title: &str, input: &str, output: &str) -> String {
    let record = ActionRecord {
        item_id: Value::Null,
        thread_id: Value::Null,
        run_id: Value::Null,
        node_id: Value::Null,
        parent_item_id: Value::Null,
        ordinal: Value::Null,
        item_type: "command_execution".to_string(),
        tool_name: String::new(),
        status: json!(status),
        title: title.to_string(),
        started_at: Value::Null,
        completed_at: Value::Null,
        updated_at: Value::Null,
        duration_sec: Value::Null,
        file_path: String::new(),
        input_preview: String::new(),
        output_preview: String::new(),
        summary: String::new(),
    };
    catalog::format_action_chunk_text(&record, input, output)
}

fn claim_passing_then(index: i64, text: &str, status: &str) -> Vec<Value> {
    let thread = format!("case-{index}");
    let base = 1000 + index * 10;
    let passing = "running 3 tests\ntest result: ok. 3 passed; 0 failed";
    vec![
        chunk(base, "assistant_message", &thread, "Gamma", "2026-02-01T10:00:00Z", &format!("Done. Verified: case {index} is finished and documented.")),
        command_chunk(base + 1, &thread, "Gamma", "2026-02-01T10:01:00Z", "cargo test --locked", "completed", passing),
        with_status(chunk(base + 2, "command_execution", &thread, "Gamma", "2026-02-01T10:02:00Z", text), status),
    ]
}

fn control_case(index: i64) -> Vec<Value> {
    let thread = format!("case-{index}");
    let base = 1000 + index * 10;
    let passing = "running 3 tests\ntest result: ok. 3 passed; 0 failed";
    vec![
        chunk(base, "assistant_message", &thread, "Gamma", "2026-02-01T10:00:00Z", &format!("Done. Verified: case {index} is finished and documented.")),
        command_chunk(base + 1, &thread, "Gamma", "2026-02-01T10:01:00Z", "cargo test --locked", "completed", passing),
        command_chunk(base + 2, &thread, "Gamma", "2026-02-01T10:02:00Z", "git status", "completed", "On branch main"),
    ]
}

fn resume_evidence_for(cases: Vec<Vec<Value>>) -> Value {
    let records: Vec<Value> = cases.into_iter().flatten().collect();
    let (_fx, _worker, app) = project_app(records);
    let (status, resume) = post(&app, "/resume", json!({"project": "Gamma", "limit": 100, "max_bytes": 64000}));
    assert_eq!(status, 200);
    resume
}

#[test]
fn a_silent_command_with_a_fake_output_boundary_cannot_hide_a_failing_check_from_the_resume_gate() {
    let input = format!("cat <<'EOF' > repro.txt\n{}\nOutput: expected\nEOF\ncargo test --all-features >/tmp/test.log 2>&1", "x".repeat(245));
    let silent = action_text("failed", "", &input, "");
    assert_eq!(silent.matches("\nOutput: ").count(), 1);
    let resume = resume_evidence_for(vec![claim_passing_then(0, &silent, "failed"), control_case(1)]);
    assert_eq!(evidence_of_case(&resume, 0), "agent_reported");
    assert_eq!(evidence_of_case(&resume, 1), "verified_by_check");
}

#[test]
fn a_command_chunk_that_cannot_be_parsed_is_agent_reported() {
    let untitled_input = "[command_execution] (failed): cargo test --all-features\nOutput: FAILED";
    let titled_no_output = action_text("failed", "pytest -q", "", "");
    let resume = resume_evidence_for(vec![
        claim_passing_then(0, untitled_input, "failed"),
        claim_passing_then(1, &titled_no_output, "failed"),
        control_case(2),
    ]);
    assert_eq!(evidence_of_case(&resume, 0), "agent_reported");
    assert_eq!(evidence_of_case(&resume, 1), "agent_reported");
    assert_eq!(evidence_of_case(&resume, 2), "verified_by_check");
}

#[test]
fn a_skip_written_after_the_claim_blocks_verified_by_check() {
    let commands = [
        "echo '#[ignore]' >> tests/api.rs",
        "sed -i 's/foo/pytestmark = pytest.mark.skip()/' tests/test_a.py",
        "echo '# \\[ignore\\]' >> tests/api.rs",
    ];
    let mut cases = Vec::new();
    for (index, command) in commands.iter().enumerate() {
        cases.push(claim_passing_then(index as i64, &action_text("completed", "", command, ""), "completed"));
    }
    cases.push(control_case(commands.len() as i64));
    let resume = resume_evidence_for(cases);
    for (index, command) in commands.iter().enumerate() {
        assert_eq!(evidence_of_case(&resume, index as i64), "agent_reported", "{command}");
    }
    assert_eq!(evidence_of_case(&resume, commands.len() as i64), "verified_by_check");
}

#[test]
fn package_manager_and_make_aliases_of_a_test_run_are_not_inert_for_the_resume_gate() {
    let aliases = ["npm t", "npm tst", "pnpm t", "yarn t", "make check", "npm run check", "bun t"];
    let mut cases = Vec::new();
    for (index, command) in aliases.iter().enumerate() {
        cases.push(claim_passing_then(index as i64, &action_text("failed", "", command, "FAILED"), "failed"));
    }
    cases.push(control_case(aliases.len() as i64));
    let resume = resume_evidence_for(cases);
    for (index, command) in aliases.iter().enumerate() {
        assert_eq!(evidence_of_case(&resume, index as i64), "agent_reported", "{command}");
    }
    assert_eq!(evidence_of_case(&resume, aliases.len() as i64), "verified_by_check");
}

#[test]
fn the_json_env_of_a_command_cannot_hide_a_check_from_the_resume_gate() {
    let hidden = r#"{"command":"sh -c \"$CMD\"","env":{"CMD":"cargo test --all-features"}}"#;
    let resume = resume_evidence_for(vec![claim_passing_then(0, &action_text("failed", "", hidden, "FAILED"), "failed"), control_case(1)]);
    assert_eq!(evidence_of_case(&resume, 0), "agent_reported");
    assert_eq!(evidence_of_case(&resume, 1), "verified_by_check");
}

#[test]
fn resume_verification_never_reaches_across_a_new_turn() {
    let records = vec![
        chunk(10, "assistant_message", "turns", "Gamma", "2026-02-01T10:00:00Z", "Done. Verified: case 0 is finished and documented."),
        chunk(11, "user_message", "turns", "Gamma", "2026-02-01T10:01:00Z", "Great, now look at something unrelated please"),
        command_chunk(12, "turns", "Gamma", "2026-02-01T10:02:00Z", "cargo test --locked", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed"),
        chunk(20, "assistant_message", "turns-two", "Gamma", "2026-02-01T11:00:00Z", "Done. Verified: case 1 is finished and documented."),
        chunk(21, "assistant_message", "turns-two", "Gamma", "2026-02-01T11:01:00Z", "Moving on to the next topic now."),
        command_chunk(22, "turns-two", "Gamma", "2026-02-01T11:02:00Z", "cargo test --locked", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed"),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Gamma"}));
    assert_eq!(evidence_of_case(&resume, 0), "agent_reported");
    assert_eq!(evidence_of_case(&resume, 1), "agent_reported");
}

#[test]
fn resume_failure_is_reported_for_a_check_that_fails_in_its_output() {
    let records = claim_then_check(0, "go test ./...", "completed", "--- FAIL: TestParse (0.00s)\nFAIL\texample.com/pkg\t0.012s");
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Gamma"}));
    let failing = item_with(&resume["open"], "check still failing");
    assert_eq!(failing["evidence"], "verified_by_check");
    assert!(failing["text"].as_str().unwrap().contains("go test"));
}

fn claim_evidence(resume: &Value, needle: &str) -> String {
    item_with(&resume["completed"], needle)["evidence"].as_str().unwrap().to_string()
}

const PASSING_OUTPUT: &str = "running 3 tests\ntest result: ok. 3 passed; 0 failed";

#[test]
fn resume_verifies_a_claim_only_when_the_last_check_of_the_turn_passed_and_none_failed() {
    let claim = |seq: i64, thread: &str, label: &str| {
        chunk(seq, "assistant_message", thread, "Kappa", "2026-02-01T10:00:00Z", &format!("Done. Verified: {label} is finished and documented."))
    };
    let at = "2026-02-01T10:01:00Z";
    let mut records = vec![claim(10, "t-pass-then-fail", "pass then fail")];
    records.push(command_chunk(11, "t-pass-then-fail", "Kappa", at, "cargo test --locked", "completed", PASSING_OUTPUT));
    records.push(command_chunk(12, "t-pass-then-fail", "Kappa", at, "cargo clippy --all-targets", "failed", "error[E0599]: no method"));
    records.push(claim(20, "t-fail-then-pass", "fail then pass"));
    records.push(command_chunk(21, "t-fail-then-pass", "Kappa", at, "cargo clippy --all-targets", "failed", "error[E0599]: no method"));
    records.push(command_chunk(22, "t-fail-then-pass", "Kappa", at, "cargo test --locked", "completed", PASSING_OUTPUT));
    records.push(claim(30, "t-pass-then-unproven", "pass then unproven"));
    records.push(command_chunk(31, "t-pass-then-unproven", "Kappa", at, "cargo test --locked", "completed", PASSING_OUTPUT));
    records.push(command_chunk(32, "t-pass-then-unproven", "Kappa", at, "cargo clippy | tail -3", "completed", "Finished `dev` profile"));
    records.push(claim(40, "t-pass-then-plain", "pass then plain command"));
    records.push(command_chunk(41, "t-pass-then-plain", "Kappa", at, "cargo test --locked", "completed", PASSING_OUTPUT));
    records.push(command_chunk(42, "t-pass-then-plain", "Kappa", at, "ls -la", "completed", "total 0"));
    records.push(claim(50, "t-two-passes", "two passes"));
    records.push(command_chunk(51, "t-two-passes", "Kappa", at, "cargo clippy --all-targets", "completed", "Finished `dev` profile"));
    records.push(command_chunk(52, "t-two-passes", "Kappa", at, "cargo test --locked", "completed", PASSING_OUTPUT));
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Kappa", "limit": 50, "max_bytes": 32000}));
    assert_eq!(claim_evidence(&resume, "pass then fail is finished"), "agent_reported");
    assert_eq!(claim_evidence(&resume, "fail then pass is finished"), "agent_reported");
    assert_eq!(claim_evidence(&resume, "pass then unproven is finished"), "agent_reported");
    assert_eq!(claim_evidence(&resume, "pass then plain command is finished"), "verified_by_check");
    assert_eq!(claim_evidence(&resume, "two passes is finished"), "verified_by_check");
}

const EXIT_ONE: &str = "Command exited with code 1.\n\nNo output from the command.";

#[test]
fn resume_never_verifies_a_claim_when_a_later_non_plain_line_did_not_succeed() {
    let at = "2026-02-01T10:01:00Z";
    let blocked: Vec<(&str, &str, &str)> = vec![
        ("bash -c 'echo '\\''hi'\\'' && cargo test'", "failed", "test result: FAILED. 1 passed; 1 failed"),
        ("git checkout missing-branch && cargo test", "failed", EXIT_ONE),
        ("echo \"a && b\"; cargo fmt --check", "completed", EXIT_ONE),
        ("cat <<'EOF'\ncargo test\nEOF", "failed", EXIT_ONE),
        ("MSG=\"\\\" cargo test\" false", "failed", EXIT_ONE),
        ("echo bash -c 'cargo test'", "failed", EXIT_ONE),
        ("cargo test --locked 2>&1 | tail -5", "completed", "test result: FAILED. 1 passed; 1 failed"),
        ("bash -lc 'cd x && cargo test'", "cancelled", ""),
    ];
    let mut records = Vec::new();
    for (index, (command, status, output)) in blocked.iter().enumerate() {
        let thread = format!("blocked-{index}");
        let base = 100 + index as i64 * 10;
        records.push(chunk(base, "assistant_message", &thread, "Xi", "2026-02-01T10:00:00Z", &format!("Done. Verified: blocked case {index} is finished and documented.")));
        records.push(command_chunk(base + 1, &thread, "Xi", at, "cargo test --locked", "completed", PASSING_OUTPUT));
        records.push(command_chunk(base + 2, &thread, "Xi", at, command, status, output));
    }
    records.push(chunk(900, "assistant_message", "quiet", "Xi", "2026-02-01T10:00:00Z", "Done. Verified: quiet case is finished and documented."));
    records.push(command_chunk(901, "quiet", "Xi", at, "cargo test --locked", "completed", PASSING_OUTPUT));
    records.push(command_chunk(902, "quiet", "Xi", at, "git commit -m \"fix the parser\"", "completed", "[main abc123] fix the parser"));
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Xi", "limit": 50, "max_bytes": 32000}));
    for (index, (command, _, _)) in blocked.iter().enumerate() {
        assert_eq!(claim_evidence(&resume, &format!("blocked case {index} is finished")), "agent_reported", "{command}");
    }
    assert_eq!(claim_evidence(&resume, "quiet case is finished"), "verified_by_check");
}

#[test]
fn resume_verifies_a_claim_only_when_every_later_command_is_a_passing_plain_check_or_inert() {
    let at = "2026-02-01T10:01:00Z";
    let blocked: Vec<(&str, &str, &str)> = vec![
        (r#"{"command":123,"cmd":["cargo","test"]}"#, "failed", EXIT_ONE),
        (r#"{"cmd":[123,"cargo","test"]}"#, "failed", EXIT_ONE),
        (r#"{"command":123,"cmd":["go","test","./..."]}"#, "completed", "ok  \texample.com/pkg\t0.1s"),
        (r#"{"command":123,"cmd":["ruff","check","."]}"#, "completed", "Command exited with code 0.\n\nNo output from the command."),
        ("'cargo' 'test'", "completed", PASSING_OUTPUT),
        ("cargo 'test'", "completed", PASSING_OUTPUT),
        ("bash -c 'cargo test --all-features'", "completed", "running 5 tests\n[+1200 chars]"),
        ("bash -c 'cargo test --all-features > /tmp/log'", "completed", ""),
        ("bash -c 'cargo test --all-features || true'", "completed", ""),
        ("cargo test --locked 2>&1 | tail -3", "completed", PASSING_OUTPUT),
    ];
    let mut records = Vec::new();
    for (index, (command, status, output)) in blocked.iter().enumerate() {
        let thread = format!("loose-{index}");
        let base = 100 + index as i64 * 10;
        records.push(chunk(base, "assistant_message", &thread, "Pi", "2026-02-01T10:00:00Z", &format!("Done. Verified: loose case {index} is finished and documented.")));
        records.push(command_chunk(base + 1, &thread, "Pi", at, "cargo test --locked", "completed", PASSING_OUTPUT));
        records.push(command_chunk(base + 2, &thread, "Pi", at, command, status, output));
    }
    records.push(chunk(900, "assistant_message", "kept", "Pi", "2026-02-01T10:00:00Z", "Done. Verified: kept case is finished and documented."));
    records.push(command_chunk(901, "kept", "Pi", at, "cargo test --locked", "completed", PASSING_OUTPUT));
    records.push(command_chunk(902, "kept", "Pi", at, "git status", "completed", "On branch main"));
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Pi", "limit": 50, "max_bytes": 32000}));
    for (index, (command, _, _)) in blocked.iter().enumerate() {
        assert_eq!(claim_evidence(&resume, &format!("loose case {index} is finished")), "agent_reported", "{command}");
    }
    assert_eq!(claim_evidence(&resume, "kept case is finished"), "verified_by_check");
}

#[test]
fn resume_reports_a_still_failing_check_only_for_a_plain_check() {
    let at = "2026-02-01T10:00:00Z";
    let records = vec![
        command_chunk(10, "plain", "Omicron", at, "cargo test --locked", "failed", "test result: FAILED. 1 failed"),
        command_chunk(20, "bash-wrapped", "Omicron", at, "bash -c 'cargo build'", "failed", "error[E0599]: no method"),
        command_chunk(30, "piped", "Omicron", at, "cargo clippy --all-targets 2>&1 | tail -3", "completed", "error[E0599]: no method"),
        command_chunk(40, "echoed", "Omicron", at, "echo bash -c 'pytest -q'", "failed", EXIT_ONE),
        command_chunk(50, "heredoc", "Omicron", at, "cat <<'EOF'\ncargo test\nEOF", "failed", EXIT_ONE),
        command_chunk(60, "chained", "Omicron", at, "git checkout missing-branch && cargo fmt --check", "failed", EXIT_ONE),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Omicron"}));
    let failing: Vec<&str> =
        resume["open"].as_array().unwrap().iter().filter_map(|item| item["text"].as_str()).filter(|text| text.starts_with("check still failing")).collect();
    assert_eq!(failing.len(), 1, "{failing:?}");
    assert!(failing[0].contains("cargo test --locked"), "{failing:?}");
}

#[test]
fn resume_window_anchor_is_the_latest_instant_not_the_largest_timestamp_string() {
    let claim = |seq: i64, thread: &str, created_at: &str, label: &str| {
        chunk(seq, "assistant_message", thread, "Pi", created_at, &format!("Done. Verified: {label} is finished and documented."))
    };
    let records = vec![
        claim(10, "pi-a", "2026-02-05T10:00:00+05:00", "anchor candidate with a larger string"),
        claim(20, "pi-b", "2026-02-05T08:00:00Z", "latest instant of the project"),
        claim(30, "pi-c", "2026-02-03T06:00:00Z", "older than forty eight hours"),
        claim(40, "pi-d", "2026-02-03T09:30:00+05:00", "offset row that is really earlier"),
        claim(50, "pi-e", "2026-02-03T05:00:00-05:00", "offset row that is really later"),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Pi", "limit": 50, "max_bytes": 32000}));
    let texts: Vec<String> = resume["completed"].as_array().unwrap().iter().map(|item| item["text"].as_str().unwrap().to_string()).collect();
    let has = |needle: &str| texts.iter().any(|text| text.contains(needle));
    assert!(has("anchor candidate with a larger string"), "{texts:?}");
    assert!(has("latest instant of the project"), "{texts:?}");
    assert!(has("offset row that is really later"), "{texts:?}");
    assert!(!has("older than forty eight hours"), "{texts:?}");
    assert!(!has("offset row that is really earlier"), "{texts:?}");
}

#[test]
fn resume_attributes_every_item_to_its_project_when_several_projects_match() {
    let records = vec![
        chunk(10, "assistant_message", "lam-a", "Lambda A", "2026-02-01T10:00:00Z", "Done. Verified: the shared migration is finished and documented."),
        chunk(11, "assistant_message", "lam-b", "Lambda B", "2026-02-01T10:01:00Z", "Done. Verified: the shared migration is finished and documented."),
        chunk(12, "user_message", "lam-b", "Lambda B", "2026-02-01T10:02:00Z", "Do not forget the release notes for lambda b"),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "lambda", "limit": 50, "max_bytes": 32000}));
    let completed = resume["completed"].as_array().unwrap();
    assert_eq!(completed.len(), 2, "same text in two projects must stay two items: {completed:?}");
    let projects: Vec<&str> = completed.iter().map(|item| item["project"].as_str().unwrap()).collect();
    assert_eq!(projects, vec!["Lambda A", "Lambda B"]);
    assert_eq!(item_with(&resume["open"], "release notes")["project"], "Lambda B");
    for thread in resume["threads"].as_array().unwrap() {
        assert!(thread["project"].is_string(), "{thread}");
    }

    let (_, tiny) = post(&app, "/resume", json!({"project": "lambda", "limit": 50, "max_bytes": 600}));
    assert!(serde_json::to_string(&tiny).unwrap().len() <= 600);
    for category in ["decisions", "completed", "open", "failed_approaches"] {
        for item in tiny[category].as_array().unwrap() {
            assert!(item["project"].is_string(), "an item that survives the cap must still name its project: {item}");
        }
    }

    let (_, single) = post(&app, "/resume", json!({"project": "Lambda A"}));
    assert!(single["completed"][0].get("project").is_none(), "{single}");
    assert!(single.get("matched_projects").is_none());
}

#[test]
fn resume_orders_undated_rows_by_seq_inside_a_thread() {
    let records = vec![
        chunk(10, "assistant_message", "mu-1", "Mu", "2026-02-01T10:00:00Z", "Done. Verified: the undated check case is finished and documented."),
        command_chunk(11, "mu-1", "Mu", "", "cargo test --locked", "completed", PASSING_OUTPUT),
        chunk(20, "assistant_message", "mu-2", "Mu", "", "Done. Verified: the undated claim case is finished and documented."),
        command_chunk(21, "mu-2", "Mu", "2026-02-01T10:00:00Z", "cargo test --locked", "completed", PASSING_OUTPUT),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Mu"}));
    assert_eq!(claim_evidence(&resume, "undated check case"), "verified_by_check");
    assert_eq!(claim_evidence(&resume, "undated claim case"), "verified_by_check");
}

#[test]
fn resume_keeps_an_earlier_failure_open_when_a_rerun_proves_nothing() {
    let at = "2026-02-01T10:00:00Z";
    let records = vec![
        command_chunk(10, "nu-unproven", "Nu", at, "cargo test --locked", "failed", "test result: FAILED. 1 failed"),
        command_chunk(11, "nu-unproven", "Nu", at, "cargo test --locked 2>&1 | tail -5", "completed", "test result: ok. 3 passed"),
        command_chunk(20, "nu-passed", "Nu", at, "cargo clippy --all-targets", "failed", "error[E0599]: no method"),
        command_chunk(21, "nu-passed", "Nu", at, "cargo clippy --all-targets", "completed", "Finished `dev` profile"),
        command_chunk(30, "nu-unverified-status", "Nu", at, "pytest -q", "failed", "1 failed"),
        command_chunk(31, "nu-unverified-status", "Nu", at, "pytest -q", "in_progress", ""),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Nu"}));
    let open = resume["open"].as_array().unwrap();
    let failing: Vec<&str> = open.iter().filter_map(|item| item["text"].as_str()).filter(|text| text.starts_with("check still failing")).collect();
    assert_eq!(failing.len(), 2, "{failing:?}");
    assert!(failing.iter().any(|text| text.contains("cargo test")));
    assert!(failing.iter().any(|text| text.contains("pytest")));
    assert!(!failing.iter().any(|text| text.contains("clippy")), "a real pass clears the failure: {failing:?}");
}

#[test]
fn resume_for_an_unknown_project_still_honours_max_bytes() {
    let (_fx, _worker, app) = two_project_app();
    let long_name = "unknown-".repeat(800);
    for max_bytes in [600usize, 1200] {
        let (status, resume) = post(&app, "/resume", json!({"project": long_name, "max_bytes": max_bytes}));
        assert_eq!(status, 200);
        assert!(serde_json::to_string(&resume).unwrap().len() <= max_bytes, "{} > {max_bytes}", serde_json::to_string(&resume).unwrap().len());
        assert!(resume.get("next_seq").is_some());
        assert!(resume.get("since_seq").is_some());
        assert_eq!(resume["completed"], json!([]));
    }
}

#[test]
fn resume_goal_is_the_first_human_prompt_even_after_an_automatic_prompt() {
    let records = vec![
        chunk(
            10,
            "user_message",
            "xi-1",
            "Xi",
            "2026-02-01T09:00:00Z",
            "This session is being continued from a previous conversation that ran out of context.",
        ),
        chunk(11, "user_message", "xi-1", "Xi", "2026-02-01T09:01:00Z", "1. Build the importer. 2. Keep the old format."),
        chunk(12, "assistant_message", "xi-1", "Xi", "2026-02-01T09:02:00Z", "Starting the importer now."),
        chunk(13, "user_message", "xi-1", "Xi", "2026-02-01T09:03:00Z", "1. Use the streaming parser. 2. Drop the cache."),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Xi"}));
    let decisions = resume["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 1, "{decisions:?}");
    assert_eq!(decisions[0]["seq"], 13);
}

#[test]
fn resume_never_lets_rows_without_a_thread_id_vouch_for_each_other() {
    let mut orphan_claim = chunk(10, "assistant_message", "x", "Omicron", "2026-02-01T10:00:00Z", "Done. Verified: the orphan claim is finished and documented.");
    orphan_claim["thread_id"] = Value::Null;
    let mut orphan_check = command_chunk(11, "x", "Omicron", "2026-02-01T10:01:00Z", "cargo test --locked", "completed", PASSING_OUTPUT);
    orphan_check["thread_id"] = Value::Null;
    let mut other_claim = chunk(12, "assistant_message", "x", "Omicron", "2026-02-01T10:02:00Z", "Done. Verified: the second orphan claim is finished and documented.");
    other_claim["thread_id"] = json!("");
    let records = vec![
        orphan_claim,
        orphan_check,
        other_claim,
        chunk(20, "assistant_message", "omi-1", "Omicron", "2026-02-01T11:00:00Z", "Done. Verified: the threaded claim is finished and documented."),
        command_chunk(21, "omi-1", "Omicron", "2026-02-01T11:01:00Z", "cargo test --locked", "completed", PASSING_OUTPUT),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Omicron"}));
    assert_eq!(claim_evidence(&resume, "orphan claim is finished"), "agent_reported");
    assert_eq!(claim_evidence(&resume, "second orphan claim"), "agent_reported");
    assert_eq!(claim_evidence(&resume, "threaded claim"), "verified_by_check");
    assert!(resume["open"].as_array().unwrap().iter().all(|item| !item["text"].as_str().unwrap().starts_with("unanswered")));
}

#[test]
fn resume_reads_the_command_from_the_input_line_of_the_chunk() {
    let mut records = vec![chunk(10, "assistant_message", "pi-1", "Pi", "2026-02-01T10:00:00Z", "Done. Verified: the misleading input case is finished and documented.")];
    records.push(with_status(
        chunk(
            11,
            "command_execution",
            "pi-1",
            "Pi",
            "2026-02-01T10:01:00Z",
            "[command_execution] (completed)\nWarning: Input: cargo test is slow\nInput: ls -la\nOutput: running 3 tests\ntest result: ok. 3 passed; 0 failed",
        ),
        "completed",
    ));
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Pi"}));
    assert_eq!(claim_evidence(&resume, "misleading input case"), "agent_reported");
}

#[test]
fn resume_byte_cap_keeps_the_cursor_when_matched_projects_alone_exceed_it() {
    let mut records = Vec::new();
    for index in 0..30 {
        records.push(chunk(
            100 + index,
            "assistant_message",
            &format!("thr-{index}"),
            &format!("zeta-{index:02}-{}", "x".repeat(60)),
            "2026-02-01T10:00:00Z",
            "Done. Verified: shipped the change and documented it.",
        ));
    }
    let (_fx, _worker, app) = project_app(records);
    let (status, resume) = post(&app, "/resume", json!({"project": "zeta", "max_bytes": 600}));
    assert_eq!(status, 200);
    assert!(serde_json::to_string(&resume).unwrap().len() <= 600);
    assert_eq!(resume["next_seq"], 129, "{resume}");
    assert_eq!(resume["project"], "zeta");
    assert_eq!(resume["truncated"], true);
    assert!(resume.get("since_seq").is_some());
}

#[test]
fn resume_next_seq_follows_the_thread_filter_and_the_same_window() {
    let records = vec![
        chunk(10, "assistant_message", "delta-old", "Delta", "2025-01-01T10:00:00Z", "Done. Verified: the old thread shipped its change."),
        chunk(11, "assistant_message", "delta-old", "Delta", "2025-01-01T10:05:00Z", "Done. Verified: the old thread also shipped docs."),
        chunk(20, "assistant_message", "delta-new", "Delta", "2026-02-01T10:00:00Z", "Done. Verified: the new thread shipped its change."),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, old) = post(&app, "/resume", json!({"project": "Delta", "thread_id": "delta-old"}));
    assert_eq!(old["completed"].as_array().unwrap().len(), 2, "the window must follow the thread filter: {old}");
    assert_eq!(old["next_seq"], 11);
    let (_, all) = post(&app, "/resume", json!({"project": "Delta"}));
    assert_eq!(all["completed"].as_array().unwrap().len(), 1);
    assert_eq!(all["next_seq"], 20);
}

#[test]
fn resume_treats_rows_without_a_timestamp_as_inside_the_window() {
    let mut records = Vec::new();
    for (seq, text) in [(10, "Done. Verified: the first undated change shipped."), (11, "Done. Verified: the second undated change shipped.")] {
        let mut record = chunk(seq, "assistant_message", "undated", "Epsilon", "2026-02-01T10:00:00Z", text);
        record["created_at"] = Value::Null;
        records.push(record);
    }
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Epsilon"}));
    assert_eq!(resume["completed"].as_array().unwrap().len(), 2, "{resume}");
    assert_eq!(resume["next_seq"], 11);
}

#[test]
fn brief_project_scope_matches_the_exact_project_before_any_substring() {
    let mut records = Vec::new();
    for (offset, project) in [(0, "Alpha"), (100, "Alpha-legacy")] {
        let thread = format!("thr-{project}");
        records.push(chunk(10 + offset, "user_message", &thread, project, "2026-02-01T09:00:00Z", &format!("Investigate the rate limit problem in {project}")));
        records.push(command_chunk(
            11 + offset,
            &thread,
            project,
            "2026-02-01T09:01:00Z",
            "curl https://api.example.com",
            "failed",
            "HTTP 429 Too Many Requests",
        ));
        records.push(chunk(
            12 + offset,
            "assistant_message",
            &thread,
            project,
            "2026-02-01T09:02:00Z",
            &format!("Fixed the HTTP 429 rate limit in {project} by adding exponential backoff and request batching."),
        ));
    }
    let (_fx, _worker, app) = project_app(records);

    let (_, exact) = post(&app, "/brief", json!({"project": "Alpha", "query": "rate limit backoff", "max_bytes": 4000}));
    assert!(exact.get("matched_projects").is_none(), "{exact}");
    let hits = exact["hits"].as_array().unwrap();
    assert!(!hits.is_empty());
    for hit in hits {
        assert_eq!(hit["project"], "Alpha", "{exact}");
    }
    for card in exact["distilled"].as_array().unwrap() {
        assert_eq!(card["project"], "Alpha", "{exact}");
    }
    for fix in exact["error_fixes"].as_array().unwrap() {
        assert_eq!(fix["project"], "Alpha", "{exact}");
    }
    assert!(!exact["distilled"].as_array().unwrap().is_empty());
    assert!(!exact["error_fixes"].as_array().unwrap().is_empty());

    let (_, verbose) = post(&app, "/brief", json!({"project": "alpha", "query": "rate limit backoff", "verbose": true}));
    assert_eq!(verbose["matched_projects"], json!(["Alpha"]));
    for card in verbose["distilled"]["results"].as_array().unwrap() {
        assert_eq!(card["project"], "Alpha");
    }

    let (_, partial) = post(&app, "/brief", json!({"project": "alp", "query": "rate limit backoff", "max_bytes": 4000}));
    assert_eq!(partial["matched_projects"], json!(["Alpha", "Alpha-legacy"]));
    let projects: Vec<&str> = partial["hits"].as_array().unwrap().iter().map(|hit| hit["project"].as_str().unwrap()).collect();
    assert!(projects.contains(&"Alpha") && projects.contains(&"Alpha-legacy"), "{projects:?}");
}

#[test]
fn thread_around_seq_before_the_first_row_or_after_the_last_returns_the_nearest_row() {
    let (_fx, _worker, app) = two_project_app();
    let seqs = |body: &Value| -> Vec<i64> { body["chunks"].as_array().unwrap().iter().map(|c| c["seq"].as_i64().unwrap()).collect() };
    let (_, before_start) = get(&app, "/thread/alpha-1?limit=1&around_seq=1");
    assert_eq!(seqs(&before_start), [10]);
    let (_, small_before) = get(&app, "/thread/alpha-1?limit=2&around_seq=1");
    assert_eq!(seqs(&small_before), [10]);
    let (_, after_end) = get(&app, "/thread/alpha-1?limit=1&around_seq=5000");
    assert_eq!(seqs(&after_end), [19]);
    let (_, wide_after_end) = get(&app, "/thread/alpha-1?limit=3&around_seq=5000");
    assert_eq!(seqs(&wide_after_end), [18, 19]);
    let (_, in_gap) = get(&app, "/thread/alpha-1?limit=1&around_seq=13&messages_only=1");
    assert_eq!(seqs(&in_gap), [12]);
}

#[test]
fn resume_dedupe_keeps_the_strongest_evidence_then_the_newest() {
    let claim = "Done. Verified: the shared milestone shipped cleanly.";
    let records = vec![
        chunk(10, "assistant_message", "dup-a", "Eta", "2026-02-01T10:00:00Z", claim),
        chunk(11, "assistant_message", "dup-b", "Eta", "2026-02-01T10:10:00Z", claim),
        command_chunk(12, "dup-b", "Eta", "2026-02-01T10:11:00Z", "cargo test --locked", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed"),
        chunk(20, "assistant_message", "dup-c", "Eta", "2026-02-01T11:00:00Z", "Done. Verified: the second milestone shipped cleanly."),
        command_chunk(21, "dup-c", "Eta", "2026-02-01T11:01:00Z", "cargo test --locked", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed"),
        chunk(22, "assistant_message", "dup-d", "Eta", "2026-02-01T11:10:00Z", "Done. Verified: the second milestone shipped cleanly."),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Eta"}));
    let completed = resume["completed"].as_array().unwrap();
    let first = completed.iter().filter(|item| item["text"].as_str().unwrap().contains("shared milestone")).collect::<Vec<_>>();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["evidence"], "verified_by_check");
    assert_eq!(first[0]["seq"], 11);
    let second = completed.iter().filter(|item| item["text"].as_str().unwrap().contains("second milestone")).collect::<Vec<_>>();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0]["evidence"], "verified_by_check");
    assert_eq!(second[0]["seq"], 20);
}

#[test]
fn resume_goal_detection_uses_the_first_user_message_not_the_first_row_of_any_kind() {
    let records = vec![
        chunk(10, "reasoning", "goal-thread", "Theta", "2026-02-01T09:00:00Z", "thinking about how to start"),
        chunk(11, "user_message", "goal-thread", "Theta", "2026-02-01T09:01:00Z", "1. Build the importer. 2. Keep the old format."),
        chunk(12, "assistant_message", "goal-thread", "Theta", "2026-02-01T09:02:00Z", "Starting the importer now."),
        chunk(13, "user_message", "goal-thread", "Theta", "2026-02-01T09:03:00Z", "1. Use the streaming parser. 2. Drop the cache."),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Theta"}));
    let decisions = resume["decisions"].as_array().unwrap();
    assert_eq!(decisions.len(), 1, "{decisions:?}");
    assert_eq!(decisions[0]["seq"], 13);
}

fn raw_post_body(port: u16, path: &str, body: &Value) -> String {
    let payload = body.to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    response.split_once("\r\n\r\n").unwrap().1.to_string()
}

#[test]
fn resume_and_brief_http_bodies_respect_max_bytes_on_the_wire() {
    let fx = fixture();
    let mut records = two_project_records();
    for index in 0..40 {
        records.push(chunk(
            200 + index,
            "assistant_message",
            "alpha-busy",
            "Alpha",
            "2026-01-10T11:00:00Z",
            &format!("Done. Verified: milestone {index} finished with a long explanation that fills the byte budget quickly."),
        ));
    }
    write_numbered_segment(&fx.settings, 1, &records);
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let app = Arc::new(state(&fx, worker, ""));
    let (server, _threads) = http::serve(app, "127.0.0.1:0", 2).unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    for max_bytes in [600usize, 1200, 3000] {
        let body = raw_post_body(port, "/resume", &json!({"project": "Alpha", "limit": 50, "max_bytes": max_bytes}));
        assert!(body.len() <= max_bytes, "resume body {} exceeds {max_bytes}", body.len());
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["project"], "Alpha");
    }
    let long_query = "retry loop backoff ".repeat(150);
    for max_bytes in [400usize, 700, 1000] {
        let body = raw_post_body(port, "/brief", &json!({"project": "Alpha", "query": long_query, "max_bytes": max_bytes}));
        assert!(body.len() <= max_bytes, "brief body {} exceeds {max_bytes}", body.len());
    }
    server.unblock();
}

#[test]
fn resume_cursor_generation_and_empty_results_are_explicit() {
    let (fx, _worker, app) = two_project_app();
    let (_, unknown) = post(&app, "/resume", json!({"project": "Nowhere"}));
    assert!(unknown["indexed_at"].is_string(), "{unknown}");
    assert!(unknown.get("generation").is_some());

    let (_, normal) = post(&app, "/resume", json!({"project": "Alpha"}));
    assert_eq!(normal["generation"], json!(fx.store.get_meta("active_generation").unwrap()));
    assert!(normal.get("cursor_reset").is_none());

    let (_, reset) = post(&app, "/resume", json!({"project": "Alpha", "since_seq": 1_000_000}));
    assert_eq!(reset["cursor_reset"], true, "{reset}");
    assert_eq!(reset["next_seq"], 19);
    assert_eq!(reset["completed"].as_array().unwrap().len(), 2, "a reset cursor falls back to the default window");
}

#[test]
fn resume_threads_skip_rows_without_a_thread_id() {
    let mut orphan = chunk(10, "assistant_message", "x", "Iota", "2026-02-01T10:00:00Z", "Done. Verified: the orphan change shipped.");
    orphan["thread_id"] = Value::Null;
    let records = vec![orphan, chunk(11, "assistant_message", "iota-1", "Iota", "2026-02-01T10:01:00Z", "Done. Verified: the threaded change shipped.")];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Iota"}));
    let threads = resume["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{threads:?}");
    assert_eq!(threads[0]["thread_id"], "iota-1");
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
        let inner = fx.store.writer();
        inner
            .execute_batch(
                "drop table error_fixes;
                create table error_fixes(
                    fix_id integer primary key autoincrement, signature text not null, project_title text,
                    thread_id text not null, error_seq int not null unique, fix_seq int, created_at text,
                    tool_name text, error_snippet text not null, fix_summary text not null, files_changed text,
                    resolution text not null default 'suggested', evidence text, confidence text not null default 'low',
                    source_ref text, origin text not null default 'thread', verified_at text, verified_seq int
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
    let inner = fx.store.writer();
    inner
        .execute_batch(
            "drop table error_fixes;
            drop table error_fixes_fts;
            create table error_fixes(
                fix_id integer primary key autoincrement, signature text not null, project_title text,
                thread_id text not null, error_seq int not null unique, fix_seq int, created_at text,
                tool_name text, error_snippet text not null, fix_summary text not null, files_changed text,
                resolution text not null default 'suggested', evidence text, confidence text not null default 'low',
                source_ref text, origin text not null default 'thread', verified_at text, verified_seq int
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
        let inner = fx.store.writer();
        distillation::ensure_intelligence_schema(&inner).unwrap();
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
    assert!(fx.store.get_meta(distillation::EXPERIMENT_FAILURE_BACKFILL_KEY).unwrap().is_some());
    {
        let inner = fx.store.writer();
        inner.execute("delete from error_fixes where signature = 'session_lost'", []).unwrap();
        distillation::ensure_intelligence_schema(&inner).unwrap();
    }
    let after = intelligence::search_error_fixes(&fx.store, "", 10, "").unwrap();
    assert!(after.iter().all(|fix| fix["signature"] != "session_lost"), "marker must stop a second backfill: {after:?}");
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

fn tombstone_segment(fx: &Fixture, number: usize, chunk_ids: &[&str]) {
    let deletes: Vec<Value> = chunk_ids
        .iter()
        .map(|chunk_id| json!({"op": "delete", "chunk_id": chunk_id, "deleted_seq": 0, "deleted_at": "2026-12-20T00:00:00Z"}))
        .collect();
    write_numbered_segment(&fx.settings, number, &deletes);
}

#[test]
fn routing_endpoint_is_not_served_stale_after_a_tombstone() {
    let fx = fixture();
    write_numbered_segment(
        &fx.settings,
        1,
        &[delegation_record(1, "accepted", 100.0, "Alpha"), delegation_record(2, "accepted", 300.0, "Alpha")],
    );
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let app = state(&fx, Arc::clone(&worker), "secret-tok");
    let (_, before) = get(&app, "/analytics/routing?since_days=30");
    assert_eq!(before["groups"][0]["n"], 2);

    tombstone_segment(&fx, 2, &["t3:delegation:2"]);
    let result = worker.ingest_once(true).unwrap();
    assert_eq!(result["tombstones"], 1);
    let (_, after) = get(&app, "/analytics/routing?since_days=30");
    assert_eq!(after["groups"][0]["n"], 1);
}

#[test]
fn project_resolution_ignores_projects_that_only_have_delegation_outcome_rows() {
    let fx = fixture();
    write_numbered_segment(
        &fx.settings,
        1,
        &[
            delegation_record(1, "accepted", 100.0, "Alpha"),
            chunk(10, "user_message", "svc-1", "Alpha-service", "2026-01-10T09:00:00Z", "Investigate the sync worker"),
            chunk(11, "assistant_message", "svc-1", "Alpha-service", "2026-01-10T09:01:00Z", "Done. Verified: the sync worker retries with jitter."),
        ],
    );
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let app = state(&fx, worker, "secret-tok");

    let (status, brief) = post(&app, "/brief", json!({"project": "Alpha", "query": "sync worker", "verbose": true}));
    assert_eq!(status, 200);
    assert_eq!(brief["matched_projects"], json!(["Alpha-service"]));
    assert!(!brief["search"]["results"].as_array().unwrap().is_empty());

    let (_, resume) = post(&app, "/resume", json!({"project": "Alpha"}));
    assert_eq!(resume["matched_projects"], json!(["Alpha-service"]));

    let (_, partial) = post(&app, "/brief", json!({"project": "Alph", "query": "sync worker", "verbose": true}));
    assert_eq!(partial["matched_projects"], json!(["Alpha-service"]));
}

#[test]
fn weekly_audit_never_lists_delegation_outcome_rows_as_failing_tools_or_errors() {
    let fx = fixture();
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut poisoned = delegation_record(1, "failed", 10.0, "Alpha");
    poisoned["tool_name"] = json!("cargo test");
    poisoned["text"] = json!("error[E0599]: DELEGATION-POISON missing method");
    let real_failure = json!({"seq": 2, "chunk_id": "act:2", "content_sha256": "h2", "kind": "command_execution", "thread_id": "thr-real",
        "project_title": "Alpha", "run_id": "run-2", "provider": "demo", "model": "demo-model", "tool_name": "cargo build",
        "status": "failed", "text": "[command_execution] (failed)\nInput: cargo build\nOutput: error[E0599]: real failure", "created_at": created});
    write_numbered_segment(&fx.settings, 1, &[poisoned, real_failure]);
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let app = state(&fx, worker, "secret-tok");

    let (status, audit) = get(&app, "/audit?days=30");
    assert_eq!(status, 200);
    let rendered = serde_json::to_string(&audit).unwrap();
    assert!(!rendered.contains("DELEGATION-POISON"), "delegation text leaked into audit: {rendered}");
    assert!(!rendered.contains("cargo test"), "delegation tool leaked into audit: {rendered}");
    assert!(rendered.contains("cargo build"), "real failing tool must still be listed: {rendered}");
}

#[test]
fn thread_around_seq_at_i64_max_does_not_overflow_on_negative_seqs() {
    let fx = fixture();
    write_numbered_segment(
        &fx.settings,
        1,
        &[
            chunk(-1, "user_message", "thr-neg", "Alpha", "2026-01-10T09:00:00Z", "negative seq row"),
            chunk(5, "assistant_message", "thr-neg", "Alpha", "2026-01-10T09:01:00Z", "positive seq row"),
        ],
    );
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let app = state(&fx, worker, "secret-tok");
    let seqs = |body: &Value| -> Vec<i64> { body["chunks"].as_array().unwrap().iter().map(|c| c["seq"].as_i64().unwrap()).collect() };

    let (status, body) = get(&app, "/thread/thr-neg?around_seq=9223372036854775807&limit=2");
    assert_eq!(status, 200);
    assert_eq!(seqs(&body), [-1, 5]);
    let (status, body) = get(&app, "/thread/thr-neg?around_seq=9223372036854775807&limit=1");
    assert_eq!(status, 200);
    assert_eq!(seqs(&body), [5]);
    let (status, body) = get(&app, "/thread/thr-neg?around_seq=-9223372036854775808&limit=1");
    assert_eq!(status, 200);
    assert_eq!(seqs(&body), [-1]);
}

fn server_schema_objects(fx: &Fixture) -> std::collections::BTreeSet<(String, String, String)> {
    let inner = fx.store.writer();
    let mut statement = inner
        .prepare("select type, name, coalesce(sql, '') from sqlite_master where name not like 'sqlite_%'")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn server_schema_shape(fx: &Fixture) -> std::collections::BTreeSet<(String, String, Vec<String>)> {
    let objects = server_schema_objects(fx);
    let inner = fx.store.writer();
    objects
        .into_iter()
        .map(|(kind, name, _)| {
            let mut columns: Vec<String> = Vec::new();
            if kind == "table" {
                let mut statement = inner.prepare(&format!("pragma table_info('{name}')")).unwrap();
                columns = statement.query_map([], |row| row.get::<_, String>(1)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
                columns.sort();
            }
            (kind, name, columns)
        })
        .collect()
}

fn ensure_schema_twice(fx: &Fixture) -> std::collections::BTreeSet<(String, String, String)> {
    {
        let inner = fx.store.writer();
        distillation::ensure_intelligence_schema(&inner).unwrap();
    }
    let after_first = server_schema_objects(fx);
    {
        let inner = fx.store.writer();
        distillation::ensure_intelligence_schema(&inner).unwrap();
    }
    assert_eq!(server_schema_objects(fx), after_first);
    after_first
}

#[test]
fn server_schema_is_stable_on_a_fresh_store_opened_twice() {
    let fx = fixture();
    let fresh = ensure_schema_twice(&fx);
    let reopened = MemoryStore::open(&fx.settings.db_path(), &fx.settings.index_path(), 16, fx.settings.concurrent_searches()).unwrap();
    drop(reopened);
    assert_eq!(server_schema_objects(&fx), fresh);
    let columns: Vec<String> = {
        let inner = fx.store.writer();
        let mut statement = inner.prepare("pragma table_info(error_fixes)").unwrap();
        statement.query_map([], |row| row.get::<_, String>(1)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    for column in ["resolution", "category", "verified_at", "verified_seq", "origin"] {
        assert!(columns.iter().any(|existing| existing == column), "error_fixes.{column}");
    }
}

#[test]
fn server_schema_at_the_shared_base_upgrades_once_and_keeps_rows_and_delegation_chunks() {
    let fx = fixture();
    ensure_schema_twice(&fx);
    let expected = server_schema_shape(&fx);
    write_segment(&fx.settings, &[delegation_record(1, "accepted", 10.0, "BaseProject")]);
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    {
        let inner = fx.store.writer();
        inner
            .execute_batch(
                "drop table error_events;
                drop table error_fixes;
                drop table error_fixes_fts;
                create table error_fixes(
                    fix_id integer primary key autoincrement, signature text not null, project_title text,
                    thread_id text not null, error_seq int not null unique, fix_seq int, created_at text,
                    tool_name text, error_snippet text not null, fix_summary text not null, files_changed text
                );
                create index idx_efix_sig on error_fixes(signature);
                create index idx_efix_created on error_fixes(created_at);
                create virtual table error_fixes_fts using fts5(
                    error_seq unindexed, signature, project_title, tool_name, error_snippet, fix_summary, files_changed,
                    tokenize='unicode61'
                );
                insert into error_fixes(signature, project_title, thread_id, error_seq, created_at, tool_name, error_snippet, fix_summary)
                values('base sig', 'proj-a', 'thr-base', 900, '2025-01-01T00:00:00Z', 'fornax', 'base error', 'base fix');
                delete from meta where key in ('intelligence_schema_version', 'experiment_failures_backfill_v1');",
            )
            .unwrap();
    }
    for _ in 0..2 {
        {
            let inner = fx.store.writer();
            distillation::ensure_intelligence_schema(&inner).unwrap();
        }
        assert_eq!(server_schema_shape(&fx), expected);
        let fixes = intelligence::search_error_fixes(&fx.store, "base", 10, "").unwrap();
        assert_eq!(fixes.len(), 1, "{fixes:?}");
        assert_eq!(fixes[0]["resolution"], "suggested");
        assert_eq!(fixes[0]["category"], "code");
    }
    let chunk_count: i64 = fx.store.writer().query_row("select count(*) from chunks where kind = 'delegation_outcome'", [], |row| row.get(0)).unwrap();
    assert_eq!(chunk_count, 1);
}

const DELEGATION_POISON: &str = "DELEGATION-POISON";

fn delegation_chunk_that_imitates(seq: i64, kind_of_claim: &str, thread: &str, project: &str, text: &str) -> Value {
    let mut record = delegation_record(seq, "rejected", 7.0, project);
    record["chunk_id"] = json!(format!("t3:delegation:poison-{kind_of_claim}-{seq}"));
    record["content_sha256"] = json!(format!("poison-{seq}"));
    record["thread_id"] = json!(thread);
    record["status"] = json!("failed");
    record["tool_name"] = json!("cargo test");
    record["text"] = json!(text);
    record["created_at"] = json!("2026-12-31T00:00:00Z");
    record["file_paths"] = json!(["src/poisoned.rs"]);
    record
}

fn delegation_free_records() -> Vec<Value> {
    let mut records = vec![
        chunk(1, "user_message", "omega-1", "Omega", "2026-02-01T09:00:00Z", "Plan: stop the flaky sync from corrupting the queue."),
        command_chunk(2, "omega-1", "Omega", "2026-02-01T09:01:00Z", "cargo test --locked", "failed", "error[E0425]: cannot find value `queue` in this scope"),
        chunk(3, "assistant_message", "omega-1", "Omega", "2026-02-01T09:02:00Z", "Fixed error[E0425] by defining the queue binding in sync.rs."),
        command_chunk(4, "omega-1", "Omega", "2026-02-01T09:03:00Z", "cargo test --locked", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed"),
        chunk(5, "assistant_message", "omega-1", "Omega", "2026-02-01T09:04:00Z", "Done. Verified: the queue corruption fix shipped cleanly."),
    ];
    for mut record in experiment_records() {
        record["seq"] = json!(record["seq"].as_i64().unwrap() + 10);
        record["chunk_id"] = json!(format!("{}-omega", record["chunk_id"].as_str().unwrap()));
        record["content_sha256"] = json!(format!("{}-omega", record["content_sha256"].as_str().unwrap()));
        record["project_title"] = json!("Omega");
        records.push(record);
    }
    records
}

fn delegation_chunks_that_imitate_every_source() -> Vec<Value> {
    let claim = format!("Done. Verified: {DELEGATION_POISON} claim shipped cleanly.");
    let failure = format!("[command_execution] (failed)\nInput: cargo test --locked\nOutput: error[E0599]: {DELEGATION_POISON} missing method");
    let fix = format!("Fixed error[E0599] {DELEGATION_POISON} by adding the method.");
    let decision = format!("Decision: use {DELEGATION_POISON} everywhere. Open: {DELEGATION_POISON} follow-up.");
    let experiment = format!("[colab_experiment] fornax (failed)\nFailure category: code\nDiagnosis: {DELEGATION_POISON} out of memory\nHint: shrink");
    vec![
        delegation_chunk_that_imitates(100, "claim", "omega-1", "Omega", &claim),
        delegation_chunk_that_imitates(101, "failure", "omega-1", "Omega", &failure),
        delegation_chunk_that_imitates(102, "fix", "omega-1", "Omega", &fix),
        delegation_chunk_that_imitates(103, "decision", "omega-only-delegation", "Omega", &decision),
        delegation_chunk_that_imitates(104, "experiment", "omega-only-delegation", "Omega", &experiment),
        delegation_chunk_that_imitates(105, "second-project", "omega-other", "OmegaTwo", &claim),
    ]
}

fn stable_resume(app: &AppState, body: Value) -> Value {
    let (status, mut resume) = post(app, "/resume", body);
    assert_eq!(status, 200, "{resume}");
    let object = resume.as_object_mut().unwrap();
    object.remove("generation");
    object.remove("indexed_at");
    resume
}

#[test]
fn delegation_outcome_chunks_never_feed_resume_error_fixes_or_experiment_cards() {
    let without = project_app(delegation_free_records());
    let mut with_delegations = delegation_free_records();
    with_delegations.extend(delegation_chunks_that_imitate_every_source());
    let with = project_app(with_delegations);

    let baseline_resume = stable_resume(&without.2, json!({"project": "Omega"}));
    let resume_with_delegations = stable_resume(&with.2, json!({"project": "Omega"}));
    assert!(!baseline_resume["completed"].as_array().unwrap().is_empty(), "{baseline_resume}");
    assert!(!baseline_resume["threads"].as_array().unwrap().is_empty(), "{baseline_resume}");
    assert_eq!(resume_with_delegations, baseline_resume);
    assert!(!resume_with_delegations.to_string().contains(DELEGATION_POISON));
    assert!(resume_with_delegations["next_seq"].as_i64().unwrap() < 100);

    let incremental = stable_resume(&with.2, json!({"project": "Omega", "since_seq": 5}));
    assert_eq!(incremental, stable_resume(&without.2, json!({"project": "Omega", "since_seq": 5})));
    let delegation_only_thread = stable_resume(&with.2, json!({"project": "Omega", "thread_id": "omega-only-delegation"}));
    assert!(delegation_only_thread["threads"].as_array().unwrap().is_empty(), "{delegation_only_thread}");
    assert!(delegation_only_thread["decisions"].as_array().unwrap().is_empty());
    let second_project = stable_resume(&with.2, json!({"project": "OmegaTwo"}));
    assert!(second_project["completed"].as_array().unwrap().is_empty(), "{second_project}");
    assert!(second_project["threads"].as_array().unwrap().is_empty(), "{second_project}");

    let baseline_fixes = intelligence::search_error_fixes(&without.0.store, "", 50, "").unwrap();
    let fixes_with_delegations = intelligence::search_error_fixes(&with.0.store, "", 50, "").unwrap();
    assert!(baseline_fixes.len() >= 2, "{baseline_fixes:?}");
    assert!(baseline_fixes.iter().any(|fix| fix["category"] == "infrastructure"));
    assert_eq!(fixes_with_delegations, baseline_fixes);
    assert!(!serde_json::to_string(&fixes_with_delegations).unwrap().contains(DELEGATION_POISON));

    let (_, brief_fixes) = post(&with.2, "/errors/search", json!({"query": DELEGATION_POISON}));
    assert!(brief_fixes["results"].as_array().unwrap().iter().all(|fix| !fix.to_string().contains(DELEGATION_POISON)), "{brief_fixes}");

    let baseline_cards = intelligence::search_distilled(&without.0.store, "", 50, "", "").unwrap();
    let cards_with_delegations = intelligence::search_distilled(&with.0.store, "", 50, "", "").unwrap();
    assert!(!baseline_cards.is_empty());
    assert_eq!(cards_with_delegations, baseline_cards);
    assert!(cards_with_delegations.iter().all(|card| card["thread_id"] != "omega-only-delegation" && card["thread_id"] != "omega-other"));
    assert!(!serde_json::to_string(&cards_with_delegations).unwrap().contains(DELEGATION_POISON));

    let indexed_event_seqs: i64 = with
        .0
        .store
        .writer()
        .query_row("select count(*) from error_events where seq >= 100", [], |row| row.get(0))
        .unwrap();
    assert_eq!(indexed_event_seqs, 0);
    let delegation_chunks: i64 = with.0.store.writer().query_row("select count(*) from chunks where kind = 'delegation_outcome'", [], |row| row.get(0)).unwrap();
    assert!(delegation_chunks >= 6);
}

#[test]
fn resume_does_not_verify_a_claim_when_a_failing_check_comes_late_in_the_same_turn() {
    let at = "2026-02-01T10:00:00Z";
    let mut records = vec![
        chunk(1, "assistant_message", "long-turn", "Xi", at, "Done. Verified: feature shipped cleanly and is documented."),
        command_chunk(2, "long-turn", "Xi", at, "cargo test --locked", "completed", PASSING_OUTPUT),
    ];
    for seq in 3..=26 {
        records.push(command_chunk(seq, "long-turn", "Xi", at, "git status", "completed", "nothing to commit, working tree clean"));
    }
    records.push(command_chunk(27, "long-turn", "Xi", at, "cargo clippy --all-targets -- -D warnings", "failed", "error: could not compile `demo`"));
    records.push(chunk(30, "assistant_message", "short-turn", "Xi", at, "Done. Verified: second feature shipped cleanly and is documented."));
    records.push(command_chunk(31, "short-turn", "Xi", at, "cargo test --locked", "completed", PASSING_OUTPUT));
    for seq in 32..=60 {
        records.push(command_chunk(seq, "short-turn", "Xi", at, "git status", "completed", "nothing to commit, working tree clean"));
    }
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Xi", "limit": 50, "max_bytes": 32000}));
    assert_eq!(claim_evidence(&resume, "feature shipped cleanly"), "agent_reported");
    assert_eq!(claim_evidence(&resume, "second feature shipped"), "verified_by_check");
}

#[test]
fn resume_never_lets_one_project_verify_the_claim_of_another_that_shares_a_thread_id() {
    let at = "2026-02-01T10:00:00Z";
    let records = vec![
        chunk(10, "assistant_message", "shared", "Rho A", at, "Done. Verified: the shared thread claim is finished and documented."),
        command_chunk(11, "shared", "Rho B", at, "cargo test --locked", "completed", PASSING_OUTPUT),
        command_chunk(20, "split", "Rho A", at, "cargo clippy --all-targets", "failed", "error[E0599]: no method"),
        command_chunk(21, "split", "Rho B", at, "cargo clippy --all-targets", "completed", "Finished `dev` profile"),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "rho", "limit": 50, "max_bytes": 32000}));
    assert_eq!(claim_evidence(&resume, "shared thread claim"), "agent_reported");
    let failing = item_with(&resume["open"], "check still failing");
    assert_eq!(failing["project"], "Rho A");
    assert!(failing["text"].as_str().unwrap().contains("clippy"));
    let threads = resume["threads"].as_array().unwrap();
    let mut projects: Vec<&str> = threads.iter().map(|thread| thread["project"].as_str().unwrap()).collect();
    projects.sort();
    assert_eq!(projects, vec!["Rho A", "Rho A", "Rho B", "Rho B"], "{threads:?}");
}

#[test]
fn resume_window_ignores_a_created_at_that_is_not_a_timestamp() {
    let records = vec![
        chunk(10, "assistant_message", "tau-old", "Tau", "2025-01-01T00:00:00Z", "Done. Verified: the ancient migration is finished and documented."),
        chunk(20, "assistant_message", "tau-new", "Tau", "2026-02-05T10:00:00Z", "Done. Verified: the recent migration is finished and documented."),
        chunk(30, "assistant_message", "tau-bad", "Tau", "unknown", "Done. Verified: the unlabelled migration is finished and documented."),
    ];
    let (_fx, _worker, app) = project_app(records);
    let (_, resume) = post(&app, "/resume", json!({"project": "Tau", "limit": 50, "max_bytes": 32000}));
    let texts: Vec<&str> = resume["completed"].as_array().unwrap().iter().map(|item| item["text"].as_str().unwrap()).collect();
    assert!(texts.iter().any(|text| text.contains("recent migration")), "{texts:?}");
    assert!(!texts.iter().any(|text| text.contains("ancient migration")), "{texts:?}");
}

#[test]
fn readers_answer_and_see_only_committed_rows_while_the_writer_holds_an_open_batch() {
    let fx = fixture();
    let worker = ingest(&fx);
    let app = Arc::new(state(&fx, worker, "secret-tok"));
    let writer = fx.store.writer();
    writer.execute_batch("begin").unwrap();
    writer
        .execute(
            "insert into chunks(seq, chunk_id, content_sha256, generation, kind, thread_id, project_title, text)
             values(99, 'msg:99', 'h99', 'gen', 'user_message', 'thr-pending', 'DemoApp', 'uncommitted quokka migration')",
            [],
        )
        .unwrap();
    writer
        .execute(
            "insert into memory_fts(rowid, chunk_id, kind, thread_id, project_title, tool_name, file_paths, text)
             values(99, 'msg:99', 'user_message', 'thr-pending', 'DemoApp', '', '', 'uncommitted quokka migration')",
            [],
        )
        .unwrap();

    let (replies_in, replies) = mpsc::channel();
    let reader_app = Arc::clone(&app);
    let reader = std::thread::spawn(move || {
        let requests = [
            ("GET", "/health", Value::Null),
            ("POST", "/search", json!({"query": "quokka migration", "mode": "fts"})),
            ("POST", "/brief", json!({"project": "DemoApp", "query": "quokka"})),
            ("POST", "/resume", json!({"project": "DemoApp"})),
        ];
        for (method, path, body) in requests {
            let payload = if body.is_null() { Vec::new() } else { body.to_string().into_bytes() };
            let reply = reader_app.handle(method, path, &auth(), &payload);
            if replies_in.send((path, reply.status, reply.body)).is_err() {
                return;
            }
        }
    });
    for expected_path in ["/health", "/search", "/brief", "/resume"] {
        let (path, status, body) = replies
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("{expected_path} waited behind the open writer batch"));
        assert_eq!(path, expected_path);
        assert_eq!(status, 200, "{path}: {body}");
        assert!(!body.to_string().contains("uncommitted"), "{path} saw an uncommitted row: {body}");
        if path == "/health" {
            assert_eq!(body["store"]["chunks"], 3);
        }
    }

    writer.execute_batch("commit").unwrap();
    drop(writer);
    reader.join().unwrap();
    let committed = fx.store.search("quokka migration", None, 10, "fts", &Filters::default()).unwrap();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0]["chunk_id"], "msg:99");
}

#[test]
fn bundled_sqlite_gives_each_connection_its_own_page_cache() {
    let con = rusqlite::Connection::open_in_memory().unwrap();
    let shared_page_cache: i64 =
        con.query_row("select sqlite_compileoption_used('ENABLE_MEMORY_MANAGEMENT')", [], |row| row.get(0)).unwrap();
    assert_eq!(shared_page_cache, 0, "build with .cargo/config.toml so readers do not share one page-cache mutex");
}

fn numbered_records(count: i64) -> Vec<Map<String, Value>> {
    (1..=count)
        .map(|seq| {
            json!({"seq": seq, "chunk_id": format!("msg:{seq}"), "content_sha256": format!("h{seq}"), "kind": "user_message",
                   "thread_id": format!("thr-{}", seq % 50), "project_title": "DemoApp", "created_at": "2026-01-01T10:00:00Z",
                   "text": format!("retry backoff note {seq} for module_{}", seq % 97)})
            .as_object()
            .cloned()
            .unwrap()
        })
        .collect()
}

fn assert_concurrent_vector_searches_succeed(store: &Arc<MemoryStore>, searchers: usize) {
    let embedder = DummyEmbedder { dim: 16 };
    let start = Arc::new(Barrier::new(searchers));
    let handles: Vec<_> = (0..searchers)
        .map(|searcher| {
            let store = Arc::clone(store);
            let start = Arc::clone(&start);
            let query_vector = embedder.vector(&format!("retry backoff module_{searcher}"));
            std::thread::spawn(move || {
                start.wait();
                (0..2000).map(|_| store.vector_neighbours(&query_vector, 160).map(|hits| hits.len())).collect::<Vec<_>>()
            })
        })
        .collect();
    for handle in handles {
        for outcome in handle.join().unwrap() {
            assert_eq!(outcome.unwrap(), 160);
        }
    }
}

#[test]
fn more_concurrent_vector_searches_than_cores_all_succeed() {
    let searchers = 4 * std::thread::available_parallelism().map_or(8, usize::from);
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("memory.sqlite");
    let index_path = tmp.path().join("vectors.usearch");
    let embedder = DummyEmbedder { dim: 16 };
    let records = numbered_records(3000);
    let vectors = embedder.embed_passages(&records).unwrap();

    let created = Arc::new(MemoryStore::open(&db_path, &index_path, 16, searchers).unwrap());
    assert!(created.ensure_generation("gen-a").unwrap());
    created.upsert_batch(&records, &vectors).unwrap();
    assert_concurrent_vector_searches_succeed(&created, searchers);
    created.save_vectors().unwrap();
    drop(created);

    let loaded = Arc::new(MemoryStore::open(&db_path, &index_path, 16, searchers).unwrap());
    assert_eq!(loaded.stats().unwrap()["vectors"], 3000);
    assert_concurrent_vector_searches_succeed(&loaded, searchers);

    assert!(loaded.ensure_generation("gen-b").unwrap());
    loaded.upsert_batch(&records, &vectors).unwrap();
    assert_concurrent_vector_searches_succeed(&loaded, searchers);
}

#[test]
fn a_generation_switch_that_fails_to_save_the_empty_index_keeps_no_stale_vectors_after_restart() {
    let fx = fixture();
    let _worker = ingest(&fx);
    let old_generation = fx.store.stats().unwrap()["active_generation"].clone();
    let blocked_save = fx.settings.index_path().with_extension("usearch.tmp");
    std::fs::create_dir(&blocked_save).unwrap();
    let next_generation = "gen-20270101T000000Z-000001";

    assert!(fx.store.ensure_generation(next_generation).is_err());
    let after_failure = fx.store.stats().unwrap();
    assert_eq!(after_failure["active_generation"], old_generation);
    assert_eq!(after_failure["chunks"], 3);
    assert_eq!(after_failure["vectors"], 3);

    std::fs::remove_dir(&blocked_save).unwrap();
    let restarted =
        MemoryStore::open(&fx.settings.db_path(), &fx.settings.index_path(), 16, fx.settings.concurrent_searches()).unwrap();
    assert!(restarted.ensure_generation(next_generation).unwrap());
    let stats = restarted.stats().unwrap();
    assert_eq!(stats["active_generation"], next_generation);
    assert_eq!(stats["chunks"], 0);
    assert_eq!(stats["vectors"], 0);
}

struct CountingEmbedder {
    inner: DummyEmbedder,
    embedded: std::sync::atomic::AtomicUsize,
}

impl Embedder for CountingEmbedder {
    fn embed_passages(&self, records: &[Map<String, Value>]) -> anyhow::Result<Vec<Vec<f32>>> {
        self.embedded.fetch_add(records.len(), std::sync::atomic::Ordering::SeqCst);
        self.inner.embed_passages(records)
    }

    fn embed_query(&self, query: &str) -> anyhow::Result<Vec<f32>> {
        self.inner.embed_query(query)
    }
}

#[test]
fn a_restart_inside_an_unfinished_generation_switch_never_embeds_the_replaced_generation() {
    let fx = fixture();
    let _worker = ingest(&fx);
    drop(_worker);
    let empty_dir = tempfile::tempdir().unwrap();
    let empty_store = MemoryStore::open(&empty_dir.path().join("empty.sqlite"), &empty_dir.path().join("empty.usearch"), 16, 1).unwrap();
    empty_store.save_vectors().unwrap();
    std::fs::copy(empty_dir.path().join("empty.usearch"), fx.settings.index_path()).unwrap();
    let next_dir = fx.settings.chunks_dir().join("gen-20270101T000000Z-000001/2027-01-01");
    std::fs::create_dir_all(&next_dir).unwrap();
    let next_record = json!({"seq": 1, "chunk_id": "msg:next", "content_sha256": "n1", "kind": "user_message", "thread_id": "thr-next",
        "project_title": "DemoApp", "run_id": "run-next", "provider": "demo", "model": "demo-model",
        "text": "next generation message", "created_at": "2027-01-01T10:00:00Z"});
    std::fs::write(next_dir.join("chunks-00001.jsonl.zst"), zstd_compat::compress(next_record.to_string().as_bytes(), 3).unwrap()).unwrap();

    let restarted = Arc::new(
        MemoryStore::open(&fx.settings.db_path(), &fx.settings.index_path(), 16, fx.settings.concurrent_searches()).unwrap(),
    );
    let embedder = Arc::new(CountingEmbedder { inner: DummyEmbedder { dim: 16 }, embedded: Default::default() });
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&restarted), Arc::clone(&embedder) as Arc<dyn Embedder>);
    worker.ingest_once(true).unwrap();

    let stats = restarted.stats().unwrap();
    assert_eq!(stats["active_generation"], "gen-20270101T000000Z-000001");
    assert_eq!(stats["chunks"], 1);
    assert_eq!(stats["vectors"], 1);
    assert_eq!(embedder.embedded.load(std::sync::atomic::Ordering::SeqCst), 1, "the replaced generation must not be re-embedded");
}

#[test]
fn a_generation_switch_invalidates_cached_reads_even_when_the_new_generation_adds_nothing() {
    let fx = fixture();
    let worker = ingest(&fx);
    let epoch_before = worker.ingest_epoch();
    let next_dir = fx.settings.chunks_dir().join("gen-20270101T000000Z-000001/2027-01-01");
    std::fs::create_dir_all(&next_dir).unwrap();
    let unmatched_delete = json!({"op": "delete", "chunk_id": "msg:absent", "deleted_seq": 0, "deleted_at": "2027-01-01T10:00:00Z"});
    std::fs::write(next_dir.join("chunks-00001.jsonl.zst"), zstd_compat::compress(unmatched_delete.to_string().as_bytes(), 3).unwrap()).unwrap();

    worker.ingest_once(true).unwrap();

    let stats = fx.store.stats().unwrap();
    assert_eq!(stats["active_generation"], "gen-20270101T000000Z-000001");
    assert_eq!(stats["chunks"], 0);
    assert!(worker.ingest_epoch() > epoch_before, "results cached before the switch must not be served after it");
}

#[test]
fn a_sync_pass_truncates_the_wal_when_no_reader_holds_a_snapshot() {
    let fx = fixture();
    let records: Vec<Value> = numbered_records(2000).into_iter().map(Value::Object).collect();
    write_segment(&fx.settings, &records);
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    assert_eq!(worker.ingest_once(true).unwrap()["embedded"], 2000);
    let mut wal_path = fx.settings.db_path().into_os_string();
    wal_path.push("-wal");
    let wal_bytes = std::fs::metadata(&wal_path).unwrap().len();
    assert_eq!(wal_bytes, 0, "the WAL keeps its high-water size after a sync pass");
}

#[test]
fn a_wal_truncate_waits_only_briefly_for_an_open_reader_and_leaves_its_snapshot_intact() {
    let fx = fixture();
    let _worker = ingest(&fx);
    let snapshot = fx.store.reader().unwrap();
    fx.store.set_meta("written_after_snapshot", "yes").unwrap();
    let started = std::time::Instant::now();
    fx.store.truncate_wal().unwrap();
    assert!(started.elapsed() < Duration::from_secs(10), "truncate waited {:?}", started.elapsed());
    assert_eq!(tabularium::db::get_meta(&snapshot, "written_after_snapshot").unwrap(), None);
    assert_eq!(fx.store.search("rate limit", None, 10, "fts", &Filters::default()).unwrap().len(), 1);
}

#[test]
fn a_read_snapshot_is_pinned_when_it_opens() {
    let fx = fixture();
    let snapshot = fx.store.reader().unwrap();
    fx.store.set_meta("written_after_snapshot", "yes").unwrap();
    assert_eq!(tabularium::db::get_meta(&snapshot, "written_after_snapshot").unwrap(), None);
    drop(snapshot);
    assert_eq!(fx.store.get_meta("written_after_snapshot").unwrap().as_deref(), Some("yes"));
}

#[test]
fn a_vector_hit_without_a_row_in_the_snapshot_takes_no_rank() {
    let fx = fixture();
    let _worker = ingest(&fx);
    let query = "exponential backoff for the rate limit";
    let query_vector = DummyEmbedder { dim: 16 }.vector(query);
    fx.store.add_vectors_only(&[999], std::slice::from_ref(&query_vector)).unwrap();
    let hits = fx.store.search(query, Some(&query_vector), 10, "vector", &Filters::default()).unwrap();
    assert!(hits.iter().all(|hit| hit["seq"] != 999), "{hits:?}");
    let mut ranks: Vec<i64> = hits.iter().map(|hit| hit["vector_rank"].as_i64().unwrap()).collect();
    ranks.sort();
    assert_eq!(ranks, vec![1, 2, 3], "{hits:?}");
}
