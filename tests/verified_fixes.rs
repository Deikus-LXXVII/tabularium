#![cfg(feature = "server")]

use serde_json::{json, Map, Value};
use std::sync::Arc;
use tabularium::resolution::Resolution;
use tabularium::server::config::Settings;
use tabularium::server::embedder::Embedder;
use tabularium::server::http::AppState;
use tabularium::server::intelligence;
use tabularium::server::store::MemoryStore;
use tabularium::server::worker::SyncWorker;

const PROJECT: &str = "DemoApp";

struct ZeroEmbedder;

impl Embedder for ZeroEmbedder {
    fn embed_passages(&self, records: &[Map<String, Value>]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(records.iter().map(|_| vec![0.25; 16]).collect())
    }

    fn embed_query(&self, _query: &str) -> anyhow::Result<Vec<f32>> {
        Ok(vec![0.25; 16])
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    settings: Settings,
    store: Arc<MemoryStore>,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let mut settings = Settings::from_env();
    settings.data_dir = tmp.path().join("server");
    settings.chunks_dir_override = Some(tmp.path().join("chunks"));
    settings.vector_dim = 16;
    settings.rclone_remote = String::new();
    settings.bind_host = "127.0.0.1".into();
    let store = Arc::new(MemoryStore::open(&settings.db_path(), &settings.index_path(), 16).unwrap());
    Fixture { _tmp: tmp, settings, store }
}

#[derive(Clone, Copy, PartialEq)]
enum Outcome {
    SuggestionOnly,
    EditedOnly,
    EditedThenSamePass,
    SkipAttributeAdded,
    PassedOnlyWithSkipFlag,
    OtherCheckPassed,
    VerifiedThenErrorAgain,
}

fn timestamp(day: u32, minute: u32) -> String {
    format!("2026-02-{day:02}T10:{minute:02}:00Z")
}

fn record(seq: i64, kind: &str, thread: &str, when: (u32, u32), status: &str, paths: &[&str], text: &str) -> Map<String, Value> {
    let value = json!({
        "seq": seq, "chunk_id": format!("chunk:{seq}"), "content_sha256": format!("sha{seq}"), "kind": kind,
        "thread_id": thread, "project_title": PROJECT, "run_id": "run", "provider": "demo", "model": "demo-model",
        "tool_name": kind, "status": status, "file_paths": paths, "created_at": timestamp(when.0, when.1), "text": text,
    });
    value.as_object().unwrap().clone()
}

fn failing_check(thread_word: &str) -> String {
    format!(
        "[command_execution] (failed)\nInput: cd /work/demo && CARGO_TARGET_DIR=/tmp/t cargo test --locked\nOutput: error[E0599]: no method named `frobnicate_{thread_word}` found\ntest result: FAILED"
    )
}

fn passing_check(command: &str) -> String {
    format!("[command_execution] (completed)\nInput: {command}\nOutput: test result: ok. 12 passed")
}

fn edit_chunk(diff_line: &str) -> String {
    format!("[file_change] (completed)\nFile: src/lib.rs\nInput: src/lib.rs\nOutput: --- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n{diff_line}")
}

fn transcript(thread: &str, word: &str, outcome: Outcome, first_seq: i64, day: u32) -> Vec<Map<String, Value>> {
    let seq = |offset: i64| first_seq + offset;
    let mut rows = vec![
        record(seq(0), "user_message", thread, (day, 0), "", &[], "make the test suite green again"),
        record(seq(1), "command_execution", thread, (day, 1), "failed", &[], &failing_check(word)),
    ];
    let suggestion = format!(
        "The failure comes from the missing frobnicate_{word} method, so I will add it to src/lib.rs and run the suite again."
    );
    match outcome {
        Outcome::SuggestionOnly => {
            rows.push(record(seq(2), "assistant_message", thread, (day, 2), "", &[], &suggestion));
        }
        _ => {
            let diff = if outcome == Outcome::SkipAttributeAdded { "+#[ignore]\n+fn frobnicate_stub() {}" } else { "+fn frobnicate() {}" };
            rows.push(record(seq(2), "file_change", thread, (day, 2), "completed", &["src/lib.rs"], &edit_chunk(diff)));
            rows.push(record(seq(3), "assistant_message", thread, (day, 3), "", &[], &suggestion));
        }
    }
    match outcome {
        Outcome::EditedThenSamePass | Outcome::SkipAttributeAdded | Outcome::VerifiedThenErrorAgain => {
            rows.push(record(seq(4), "command_execution", thread, (day, 4), "completed", &[], &passing_check("cargo test --locked 2>&1 | tail -20")));
        }
        Outcome::PassedOnlyWithSkipFlag => {
            rows.push(record(seq(4), "command_execution", thread, (day, 4), "completed", &[], &passing_check("cargo test --locked -- --skip frobnicate")));
        }
        Outcome::OtherCheckPassed => {
            rows.push(record(seq(4), "command_execution", thread, (day, 4), "completed", &[], &passing_check("cargo build")));
        }
        Outcome::SuggestionOnly | Outcome::EditedOnly => {}
    }
    if outcome == Outcome::VerifiedThenErrorAgain {
        rows.push(record(seq(5), "command_execution", thread, (day, 9), "failed", &[], &failing_check(word)));
    }
    rows
}

fn ingest(fx: &Fixture, rows: &[Map<String, Value>]) {
    let vectors = vec![vec![0.25f32; 16]; rows.len()];
    fx.store.upsert_batch(rows, &vectors).unwrap();
    intelligence::refresh_intelligence(&fx.store).unwrap();
}

fn tombstone(fx: &Fixture, rows: &[Map<String, Value>], only_kinds: &[&str]) {
    let tombstones: Vec<Map<String, Value>> = rows
        .iter()
        .filter(|row| only_kinds.is_empty() || only_kinds.contains(&row["kind"].as_str().unwrap()))
        .map(|row| json!({"chunk_id": row["chunk_id"], "deleted_seq": 0, "deleted_at": "2026-03-01T00:00:00Z"}).as_object().unwrap().clone())
        .collect();
    fx.store.apply_tombstones(&tombstones).unwrap();
}

fn fixes(fx: &Fixture) -> Vec<Value> {
    intelligence::search_error_fixes(&fx.store, "frobnicate", 10, "").unwrap()
}

fn fix_for(fx: &Fixture, thread: &str) -> Value {
    fixes(fx).into_iter().find(|fix| fix["thread_id"] == thread).unwrap_or_else(|| panic!("no pair for {thread}"))
}

#[test]
fn failing_cargo_test_then_edit_then_same_test_passing_is_verified() {
    let fx = fixture();
    ingest(&fx, &transcript("thr-verified", "alpha", Outcome::EditedThenSamePass, 100, 1));
    let fix = fix_for(&fx, "thr-verified");
    assert_eq!(fix["resolution"], "verified");
    assert_eq!(fix["confidence"], "high");
    assert_eq!(fix["evidence"]["check_command"], "cargo test --locked");
    assert_eq!(fix["evidence"]["same_check_passed"], true);
    assert_eq!(fix["evidence"]["error_recurred"], false);
    assert_eq!(fix["evidence"]["changed_files"], 1);
    assert!(fix["source_ref"].as_str().unwrap().contains("thr-verified"));
    assert!(fix.get("warning").is_none());
}

#[test]
fn passing_only_after_adding_a_skip_is_not_verified() {
    let fx = fixture();
    ingest(&fx, &transcript("thr-ignore-attr", "beta", Outcome::SkipAttributeAdded, 200, 1));
    ingest(&fx, &transcript("thr-skip-flag", "gamma", Outcome::PassedOnlyWithSkipFlag, 300, 2));
    for thread in ["thr-ignore-attr", "thr-skip-flag"] {
        let fix = fix_for(&fx, thread);
        assert_eq!(fix["resolution"], "attempted", "{thread}");
        assert_eq!(fix["evidence"]["same_check_passed"], false, "{thread}");
        assert_eq!(fix["confidence"], "medium", "{thread}");
    }
}

#[test]
fn without_a_passing_rerun_of_the_same_check_the_fix_stays_attempted_or_suggested() {
    let fx = fixture();
    ingest(&fx, &transcript("thr-edit-only", "delta", Outcome::EditedOnly, 400, 1));
    ingest(&fx, &transcript("thr-other-check", "epsilon", Outcome::OtherCheckPassed, 500, 2));
    ingest(&fx, &transcript("thr-text-only", "zeta", Outcome::SuggestionOnly, 600, 3));
    assert_eq!(fix_for(&fx, "thr-edit-only")["resolution"], "attempted");
    assert_eq!(fix_for(&fx, "thr-other-check")["resolution"], "attempted");
    let suggested = fix_for(&fx, "thr-text-only");
    assert_eq!(suggested["resolution"], "suggested");
    assert_eq!(suggested["confidence"], "low");
    assert_eq!(suggested["evidence"]["changed_files"], 0);
}

#[test]
fn error_returning_in_the_same_thread_marks_the_fix_regressed_with_a_warning() {
    let fx = fixture();
    ingest(&fx, &transcript("thr-regressed", "eta", Outcome::VerifiedThenErrorAgain, 700, 1));
    let regressed = fix_for(&fx, "thr-regressed");
    assert_eq!(regressed["resolution"], "regressed");
    assert_eq!(regressed["evidence"]["error_recurred"], true);
    assert_eq!(regressed["confidence"], "low");
    assert!(regressed["warning"].as_str().unwrap().contains("same error returned"));
}

#[test]
fn error_returning_in_a_later_thread_of_the_project_marks_the_fix_regressed_until_that_thread_is_deleted() {
    let fx = fixture();
    ingest(&fx, &transcript("thr-fixed", "theta", Outcome::EditedThenSamePass, 800, 1));
    assert_eq!(fix_for(&fx, "thr-fixed")["resolution"], "verified");
    let later = transcript("thr-later", "theta", Outcome::SuggestionOnly, 900, 5);
    ingest(&fx, &later);
    assert_eq!(fix_for(&fx, "thr-fixed")["resolution"], "regressed");
    tombstone(&fx, &later, &[]);
    assert_eq!(fix_for(&fx, "thr-fixed")["resolution"], "verified");
}

#[test]
fn results_rank_verified_then_attempted_then_suggested_then_regressed_and_filter_by_minimum() {
    let fx = fixture();
    ingest(&fx, &transcript("thr-regressed", "one", Outcome::VerifiedThenErrorAgain, 1000, 9));
    ingest(&fx, &transcript("thr-suggested", "two", Outcome::SuggestionOnly, 1100, 8));
    ingest(&fx, &transcript("thr-attempted", "three", Outcome::EditedOnly, 1200, 7));
    ingest(&fx, &transcript("thr-verified", "four", Outcome::EditedThenSamePass, 1300, 6));
    let order = |rows: Vec<Value>| rows.iter().map(|r| r["thread_id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let expected = ["thr-verified", "thr-attempted", "thr-suggested", "thr-regressed"];
    assert_eq!(order(fixes(&fx)), expected);
    assert_eq!(order(intelligence::search_error_fixes(&fx.store, "", 10, "").unwrap()), expected);
    let at_least = |minimum| order(intelligence::search_error_fixes_filtered(&fx.store, "frobnicate", 10, "", Some(minimum)).unwrap());
    assert_eq!(at_least(Resolution::Verified), ["thr-verified"]);
    assert_eq!(at_least(Resolution::Attempted), ["thr-verified", "thr-attempted"]);
    assert_eq!(at_least(Resolution::Suggested), ["thr-verified", "thr-attempted", "thr-suggested"]);
    assert_eq!(at_least(Resolution::Regressed), expected);
    let top_two = intelligence::search_error_fixes(&fx.store, "frobnicate", 2, "").unwrap();
    assert_eq!(order(top_two), ["thr-verified", "thr-attempted"]);
}

#[test]
fn deleting_every_chunk_of_a_thread_removes_its_pairs_and_distilled_card() {
    let fx = fixture();
    let rows = transcript("thr-gone", "iota", Outcome::EditedThenSamePass, 1400, 1);
    ingest(&fx, &rows);
    ingest(&fx, &transcript("thr-stays", "kappa", Outcome::EditedThenSamePass, 1500, 2));
    assert_eq!(fixes(&fx).len(), 2);
    assert_eq!(intelligence::search_distilled(&fx.store, "", 10, "", "").unwrap().len(), 2);
    tombstone(&fx, &rows, &[]);
    let remaining = fixes(&fx);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["thread_id"], "thr-stays");
    assert!(intelligence::search_error_fixes(&fx.store, "frobnicate_iota", 10, "").unwrap().is_empty());
    let cards = intelligence::search_distilled(&fx.store, "", 10, "", "").unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["thread_id"], "thr-stays");
}

#[test]
fn deleting_part_of_a_thread_recomputes_the_pair_from_the_remaining_chunks() {
    let fx = fixture();
    let rows = transcript("thr-partial", "lambda", Outcome::EditedThenSamePass, 1600, 1);
    ingest(&fx, &rows);
    assert_eq!(fix_for(&fx, "thr-partial")["resolution"], "verified");
    tombstone(&fx, &rows, &["command_execution"]);
    assert!(fixes(&fx).is_empty());
    let surviving = intelligence::search_distilled(&fx.store, "", 10, "", "").unwrap();
    assert_eq!(surviving.len(), 1);

    let fx = fixture();
    let rows = transcript("thr-partial", "lambda", Outcome::EditedThenSamePass, 1600, 1);
    ingest(&fx, &rows);
    tombstone(&fx, &rows, &["file_change"]);
    let fix = fix_for(&fx, "thr-partial");
    assert_eq!(fix["resolution"], "suggested");
    assert_eq!(fix["evidence"]["changed_files"], 0);
}

#[test]
fn deleting_an_experiment_chunk_removes_its_pair() {
    let fx = fixture();
    let experiment = record(
        1700,
        "colab_experiment",
        "exp-thread",
        (3, 0),
        "failed",
        &[],
        "[colab_experiment] failed\nError: CUDA out of memory frobnicate_mu\nDiagnosis: batch is too large\nFix: halve the batch size",
    );
    ingest(&fx, std::slice::from_ref(&experiment));
    let pair = fix_for(&fx, "exp-thread");
    assert_eq!(pair["resolution"], "suggested");
    tombstone(&fx, std::slice::from_ref(&experiment), &[]);
    assert!(fixes(&fx).is_empty());
}

#[test]
fn schema_migration_adds_columns_once_and_recomputation_backfills_legacy_pairs() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("server/memory.sqlite");
    let index_path = tmp.path().join("server/vectors.usearch");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    {
        let con = rusqlite::Connection::open(&db_path).unwrap();
        con.execute_batch(
            "create table meta(key text primary key, value text);
             insert into meta values('intelligence_max_seq', '999');
             create table error_fixes(
                fix_id integer primary key autoincrement, signature text not null, project_title text,
                thread_id text not null, error_seq int not null unique, fix_seq int, created_at text,
                tool_name text, error_snippet text not null, fix_summary text not null, files_changed text
             );
             insert into error_fixes(signature, project_title, thread_id, error_seq, created_at, tool_name, error_snippet, fix_summary, files_changed)
             values('old signature', 'DemoApp', 'thr-legacy', 101, '2026-02-01T10:01:00Z', 'command_execution', 'old error frobnicate', 'old fix', '[]');",
        )
        .unwrap();
    }
    let store = MemoryStore::open(&db_path, &index_path, 16).unwrap();
    let columns = |path: &std::path::Path| -> Vec<String> {
        let con = rusqlite::Connection::open(path).unwrap();
        tabularium::db::column_names(&con, "error_fixes").unwrap()
    };
    for expected in ["resolution", "evidence", "confidence", "source_ref", "origin", "verified_at"] {
        assert!(columns(&db_path).iter().any(|c| c == expected), "missing column {expected}");
    }
    let legacy = intelligence::search_error_fixes(&store, "", 5, "").unwrap();
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0]["resolution"], "suggested");
    assert_eq!(legacy[0]["confidence"], "low");
    assert_eq!(legacy[0]["source_ref"], "thr-legacy@101");
    {
        let con = rusqlite::Connection::open(&db_path).unwrap();
        let watermark: Option<String> =
            con.query_row("select value from meta where key='intelligence_max_seq'", [], |r| r.get(0)).ok();
        assert_eq!(watermark, None);
        con.execute("insert into meta values('intelligence_max_seq', '7')", []).unwrap();
    }
    drop(store);
    let reopened = MemoryStore::open(&db_path, &index_path, 16).unwrap();
    let con = rusqlite::Connection::open(&db_path).unwrap();
    let watermark: String = con.query_row("select value from meta where key='intelligence_max_seq'", [], |r| r.get(0)).unwrap();
    assert_eq!(watermark, "7");
    assert_eq!(intelligence::search_error_fixes(&reopened, "", 5, "").unwrap().len(), 1);

    let rows = transcript("thr-legacy", "nu", Outcome::EditedThenSamePass, 100, 1);
    let vectors = vec![vec![0.25f32; 16]; rows.len()];
    reopened.upsert_batch(&rows, &vectors).unwrap();
    con.execute("delete from meta where key='intelligence_max_seq'", []).unwrap();
    intelligence::refresh_intelligence(&reopened).unwrap();
    let recomputed = intelligence::search_error_fixes(&reopened, "frobnicate", 5, "").unwrap();
    assert_eq!(recomputed.len(), 1);
    assert_eq!(recomputed[0]["thread_id"], "thr-legacy");
    assert_eq!(recomputed[0]["resolution"], "verified");
}

#[test]
fn http_endpoint_filters_by_min_resolution_and_brief_reports_resolution() {
    let fx = fixture();
    ingest(&fx, &transcript("thr-attempted", "xi", Outcome::EditedOnly, 2000, 1));
    ingest(&fx, &transcript("thr-verified", "omicron", Outcome::EditedThenSamePass, 2100, 2));
    let embedder: Arc<dyn Embedder> = Arc::new(ZeroEmbedder);
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&embedder));
    let app = AppState::new(fx.settings.clone(), Arc::clone(&fx.store), embedder, worker, "secret-tok".to_string());
    let headers = vec![("Authorization".to_string(), "Bearer secret-tok".to_string()), ("Host".to_string(), "127.0.0.1:8742".to_string())];
    let post = |path: &str, body: Value| {
        let reply = app.handle("POST", path, &headers, body.to_string().as_bytes());
        (reply.status, reply.body)
    };
    let (status, all) = post("/errors/search", json!({"query": "frobnicate", "compact": true}));
    assert_eq!(status, 200);
    assert_eq!(all["results"][0]["resolution"], "verified");
    assert_eq!(all["results"][0]["evidence"]["check_command"], "cargo test --locked");
    assert_eq!(all["results"][1]["resolution"], "attempted");
    let (_, strict) = post("/errors/search", json!({"query": "frobnicate", "min_resolution": "verified"}));
    assert_eq!(strict["results"].as_array().unwrap().len(), 1);
    assert_eq!(strict["results"][0]["thread_id"], "thr-verified");
    let (status, _) = post("/errors/search", json!({"query": "frobnicate", "min_resolution": "bogus"}));
    assert_eq!(status, 400);
    let (status, brief) = post("/brief", json!({"query": "frobnicate", "project": PROJECT}));
    assert_eq!(status, 200);
    assert_eq!(brief["error_fixes"][0]["resolution"], "verified");
    assert_eq!(brief["error_fixes"][0]["confidence"], "high");
}
