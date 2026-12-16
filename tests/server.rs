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
                "[command_execution] (completed)\nInput: cargo test --locked\nOutput: test result: ok. 12 passed; 0 failed",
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
