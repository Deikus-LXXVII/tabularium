#![cfg(feature = "server")]

use serde_json::{json, Map, Value};
use std::sync::Arc;
use tabularium::catalog::{self, ActionRecord};
use tabularium::resolution::Resolution;
use tabularium::server::config::Settings;
use tabularium::server::embedder::Embedder;
use tabularium::server::http::AppState;
use tabularium::server::intelligence;
use tabularium::server::store::MemoryStore;
use tabularium::server::worker::SyncWorker;

const PROJECT: &str = "DemoApp";
const WORKSPACE: &str = "/work/demo";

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
        "thread_id": thread, "project_title": PROJECT, "workspace_root": WORKSPACE, "run_id": "run", "provider": "demo", "model": "demo-model",
        "tool_name": kind, "status": status, "file_paths": paths, "created_at": timestamp(when.0, when.1), "text": text,
    });
    value.as_object().unwrap().clone()
}

fn failing_check(thread_word: &str) -> String {
    format!(
        "[command_execution] (failed)\nInput: CARGO_TARGET_DIR=/tmp/t cargo test --locked\nOutput: error[E0599]: no method named `frobnicate_{thread_word}` found\ntest result: FAILED"
    )
}

fn passing_output(command: &str) -> &'static str {
    let words: Vec<&str> = command.split_whitespace().collect();
    if words.contains(&"go") {
        "ok  \texample.com/pkg\t0.1s"
    } else if words.contains(&"pytest") {
        "============ 12 passed in 0.31s ============"
    } else {
        "running 12 tests\ntest result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
    }
}

fn passing_check(command: &str) -> String {
    format!("[command_execution] (completed)\nInput: {command}\nOutput: {}", passing_output(command))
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
            rows.push(record(seq(4), "command_execution", thread, (day, 4), "completed", &[], &passing_check("cargo test --locked")));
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

struct Script {
    thread: String,
    next_seq: i64,
    day: u32,
    minute: u32,
    dated: bool,
    frozen_minute: Option<u32>,
    rows: Vec<Map<String, Value>>,
}

impl Script {
    fn new(thread: &str, first_seq: i64, day: u32) -> Self {
        let mut script = Self { thread: thread.to_string(), next_seq: first_seq, day, minute: 0, dated: true, frozen_minute: None, rows: Vec::new() };
        script.push("user_message", "", &[], "make the test suite green again");
        script
    }

    fn undated(mut self) -> Self {
        self.dated = false;
        self
    }

    fn frozen(mut self) -> Self {
        self.frozen_minute = Some(30);
        self
    }

    fn push(&mut self, kind: &str, status: &str, paths: &[&str], text: &str) -> &mut Self {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.minute += 1;
        let minute = self.frozen_minute.unwrap_or(self.minute);
        let mut row = record(seq, kind, &self.thread, (self.day, minute), status, paths, text);
        if !self.dated {
            row.insert("created_at".into(), json!(""));
        }
        self.rows.push(row);
        self
    }

    fn failing(&mut self, command: &str, word: &str) -> &mut Self {
        let text = format!(
            "[command_execution] (failed)\nInput: {command}\nOutput: error[E0599]: no method named `frobnicate_{word}` found\ntest result: FAILED"
        );
        self.push("command_execution", "failed", &[], &text)
    }

    fn failing_check(&mut self, word: &str) -> &mut Self {
        self.failing("CARGO_TARGET_DIR=/tmp/t cargo test --locked", word)
    }

    fn edit(&mut self, diff: &str) -> &mut Self {
        let text = format!("[file_change] (completed)\nFile: src/lib.rs\nInput: src/lib.rs\nOutput: --- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n{diff}");
        self.push("file_change", "completed", &["src/lib.rs"], &text)
    }

    fn say(&mut self, text: &str) -> &mut Self {
        let padded = format!("{text} This message is long enough to count as an explanation of the change.");
        self.push("assistant_message", "", &[], &padded)
    }

    fn command(&mut self, status: &str, command: &str, output: &str) -> &mut Self {
        let text = format!("[command_execution] ({status})\nInput: {command}\nOutput: {output}");
        self.push("command_execution", status, &[], &text)
    }

    fn pass(&mut self, command: &str) -> &mut Self {
        self.command("completed", command, passing_output(command))
    }
}

fn all_pairs(fx: &Fixture) -> Vec<Value> {
    intelligence::search_error_fixes(&fx.store, "", 200, "").unwrap()
}

fn pairs_of(fx: &Fixture, thread: &str) -> Vec<Value> {
    all_pairs(fx).into_iter().filter(|pair| pair["thread_id"] == thread).collect()
}

fn single_pair(fx: &Fixture, thread: &str) -> Value {
    let mut pairs = pairs_of(fx, thread);
    assert_eq!(pairs.len(), 1, "pairs of {thread}: {pairs:?}");
    pairs.remove(0)
}

#[test]
fn passes_that_hide_the_exit_status_are_not_verified() {
    let fx = fixture();
    let swallowed = [
        "cargo test --locked || true",
        "cargo test --locked; true",
        "cargo test --locked || :",
        "cargo test --locked &",
        "cargo test --locked 2>&1 | tail -20",
        "cd /work/demo && cargo test --locked > /tmp/out.log 2>&1",
        "cargo test --locked > /tmp/out.log 2>&1",
        "cargo test --locked 2>/dev/null",
        "cargo test --locked 2>&1 | grep -v warning",
        "set -o pipefail; cargo test --locked 2>&1 | tail -20",
        "cargo test --locked | tee out.log",
        "cargo test --locked; echo done",
    ];
    for (index, command) in swallowed.iter().enumerate() {
        let thread = format!("thr-swallowed-{index}");
        let mut script = Script::new(&thread, 3000 + index as i64 * 10, 1);
        script.failing_check(&format!("swallowed{index}")).edit("+fn frobnicate() {}").say("Added the method.").pass(command);
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, &thread)["resolution"], "attempted", "{command}");
    }
    let honest = [
        "cargo test --locked",
        "CARGO_TARGET_DIR=/tmp/t RUST_LOG=1 nice -n 10 cargo test --locked",
    ];
    for (index, command) in honest.iter().enumerate() {
        let thread = format!("thr-honest-{index}");
        let mut script = Script::new(&thread, 3200 + index as i64 * 10, 2);
        script.failing_check(&format!("honest{index}")).edit("+fn frobnicate() {}").say("Added the method.").pass(command);
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, &thread)["resolution"], "verified", "{command}");
    }
}

#[test]
fn passes_with_skipping_filters_or_selecting_environment_are_not_verified() {
    let fx = fixture();
    let narrowed = [
        "cargo test --locked -- --skip frobnicate",
        "cargo test --locked -- --ignored",
        "cargo test --locked --workspace --exclude slow",
        "PYTEST_ADDOPTS='-k nothing' cargo test --locked",
        "SKIP_SLOW=1 cargo test --locked",
    ];
    for (index, command) in narrowed.iter().enumerate() {
        let thread = format!("thr-narrowed-{index}");
        let mut script = Script::new(&thread, 3400 + index as i64 * 10, 3);
        script.failing_check(&format!("narrowed{index}")).edit("+fn frobnicate() {}").say("Added the method.").pass(command);
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, &thread)["resolution"], "attempted", "{command}");
    }
}

#[test]
fn only_a_completed_check_counts_as_a_pass() {
    let fx = fixture();
    for (index, status) in ["cancelled", "in_progress", "", "timed_out", "declined"].iter().enumerate() {
        let thread = format!("thr-status-{index}");
        let mut script = Script::new(&thread, 3600 + index as i64 * 10, 4);
        script.failing_check(&format!("status{index}")).edit("+fn frobnicate() {}").say("Added the method.");
        script.command(status, "cargo test --locked", "running 12 tests\ntest result: ok. 12 passed; 0 failed");
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, &thread)["resolution"], "attempted", "status {status:?}");
    }
    let mut script = Script::new("thr-status-completed", 3700, 4);
    script.failing_check("statusdone").edit("+fn frobnicate() {}").say("Added the method.").pass("cargo test --locked");
    ingest(&fx, &script.rows);
    assert_eq!(single_pair(&fx, "thr-status-completed")["resolution"], "verified");
}

#[test]
fn a_pass_whose_output_shows_failures_is_not_verified() {
    let fx = fixture();
    let outputs = ["test result: FAILED. 11 passed; 1 failed", "error[E0432]: unresolved import", "1 failed, 11 passed"];
    for (index, output) in outputs.iter().enumerate() {
        let thread = format!("thr-output-{index}");
        let mut script = Script::new(&thread, 3800 + index as i64 * 10, 5);
        script.failing_check(&format!("output{index}")).edit("+fn frobnicate() {}").say("Added the method.");
        script.command("completed", "cargo test --locked", output);
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, &thread)["resolution"], "attempted", "{output}");
    }
}

#[test]
fn a_failed_configuration_command_does_not_advance_the_fix() {
    let fx = fixture();
    for (index, status) in ["failed", "cancelled", "in_progress"].iter().enumerate() {
        let thread = format!("thr-config-{index}");
        let mut script = Script::new(&thread, 4000 + index as i64 * 10, 6);
        script.failing_check(&format!("config{index}")).say("Adding the dependency should fix the missing method.");
        script.command(status, "cargo add frobnicator", "error: could not find `frobnicator` in registry");
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, &thread)["resolution"], "suggested", "{status}");
    }
    let mut script = Script::new("thr-config-done", 4100, 6);
    script.failing_check("configdone").say("Adding the dependency should fix the missing method.");
    script.command("completed", "cargo add frobnicator", "Adding frobnicator v1.0.0 to dependencies");
    ingest(&fx, &script.rows);
    assert_eq!(single_pair(&fx, "thr-config-done")["resolution"], "attempted");
}

#[test]
fn a_wrong_first_attempt_cannot_lend_its_fix_to_a_later_passing_attempt() {
    let fx = fixture();
    let mut script = Script::new("thr-multi", 4200, 7);
    script
        .failing_check("multi")
        .edit("+fn wrong_guess() {}")
        .say("WRONG attempt: stubbing the method with the wrong signature.")
        .failing_check("multi")
        .edit("+fn frobnicate_multi() {}")
        .say("RIGHT attempt: implemented the method with the expected signature.")
        .pass("cargo test --locked");
    ingest(&fx, &script.rows);
    let mut pairs = pairs_of(&fx, "thr-multi");
    pairs.sort_by_key(|pair| pair["source_ref"].as_str().unwrap().to_string());
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0]["resolution"], "attempted");
    assert!(pairs[0]["fix"].as_str().unwrap().contains("WRONG"));
    assert_eq!(pairs[1]["resolution"], "verified");
    assert!(pairs[1]["fix"].as_str().unwrap().contains("RIGHT"));
    let found = intelligence::search_error_fixes(&fx.store, "frobnicate_multi", 5, "").unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["resolution"], "verified");
    assert!(found[0]["fix"].as_str().unwrap().contains("RIGHT"));
}

#[test]
fn a_repeated_failure_closes_the_earlier_attempt_even_when_nothing_ever_passes() {
    let fx = fixture();
    let mut script = Script::new("thr-never", 4300, 7);
    script
        .failing_check("never")
        .edit("+fn guess_one() {}")
        .say("First guess: add a stub with a different name than the failing call.")
        .failing_check("never")
        .edit("+fn guess_two() {}")
        .say("Second guess: add another stub that still does not match the call.");
    ingest(&fx, &script.rows);
    let pairs = pairs_of(&fx, "thr-never");
    assert_eq!(pairs.len(), 2);
    assert!(pairs.iter().all(|pair| pair["resolution"] == "attempted"));
}

#[test]
fn rust_skip_calls_and_skip_removals_do_not_block_verification() {
    let fx = fixture();
    let diffs = [("thr-rust-skip", "+let tail = rows.iter().skip(2).count();"), ("thr-deleted-ignore", "-#[ignore]\n #[test]")];
    for (index, (thread, diff)) in diffs.iter().enumerate() {
        let mut script = Script::new(thread, 4400 + index as i64 * 10, 8);
        script.failing_check(&format!("skipcase{index}")).edit(diff).say("Updated the code path.").pass("cargo test --locked");
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, thread)["resolution"], "verified", "{thread}");
    }
}

#[test]
fn skips_inserted_by_shell_edits_or_diffs_block_verification() {
    let fx = fixture();
    let sed_command = r"sed -i 's/#\[test\]/#[test]\n#[ignore]/' tests/api.rs";
    let mut sed = Script::new("thr-sed-ignore", 4500, 9);
    sed.failing_check("sedcase").say("Marking the failing test as ignored for now.");
    sed.command("completed", sed_command, "").pass("cargo test --locked");
    ingest(&fx, &sed.rows);
    assert_eq!(single_pair(&fx, "thr-sed-ignore")["resolution"], "attempted");

    let mut redirect = Script::new("thr-echo-ignore", 4520, 9);
    redirect.failing_check("echocase").say("Marking the failing test as ignored for now.");
    redirect.command("completed", "echo '#[ignore]' >> tests/api.rs", "").pass("cargo test --locked");
    ingest(&fx, &redirect.rows);
    assert_eq!(single_pair(&fx, "thr-echo-ignore")["resolution"], "suggested");

    let mut heredoc = Script::new("thr-apply-ignore", 4540, 9);
    heredoc.failing_check("applycase").say("Applying a patch that ignores the failing test.");
    heredoc.command("completed", "git apply <<'EOF'\n--- a/t.rs\n+++ b/t.rs\n@@\n+#[ignore]\n #[test]\nEOF", "").pass("cargo test --locked");
    ingest(&fx, &heredoc.rows);
    assert_eq!(single_pair(&fx, "thr-apply-ignore")["resolution"], "suggested");

    let mut removal = Script::new("thr-sed-unignore", 4560, 9);
    removal.failing_check("unignorecase").say("Removing the ignore attribute from the failing test.");
    removal.command("completed", r"sed -i '/#\[ignore\]/d' tests/api.rs", "").pass("cargo test --locked");
    ingest(&fx, &removal.rows);
    assert_eq!(single_pair(&fx, "thr-sed-unignore")["resolution"], "attempted");
}

#[test]
fn a_skip_inserted_by_a_shell_edit_chained_to_the_check_blocks_verification() {
    let fx = fixture();
    let chained_sed = r"sed -i 's/#\[test\]/#[test]\n#[ignore]/' tests/api.rs && cargo test --locked";
    let mut sed = Script::new("thr-chained-sed", 4600, 9);
    sed.failing_check("chainedsed").say("Marking the failing test as ignored for now.");
    sed.command("completed", chained_sed, "").pass("cargo test --locked");
    ingest(&fx, &sed.rows);
    assert_ne!(single_pair(&fx, "thr-chained-sed")["resolution"], "verified");

    let mut echo = Script::new("thr-chained-echo", 4620, 9);
    echo.failing_check("chainedecho").edit("+fn frobnicate() {}");
    echo.command("completed", "echo '#[ignore]' >> tests/api.rs && cargo test --locked", "").pass("cargo test --locked");
    ingest(&fx, &echo.rows);
    assert_eq!(single_pair(&fx, "thr-chained-echo")["resolution"], "attempted");
}

#[test]
fn text_inside_a_quoted_argument_is_not_a_configuration_command() {
    let fx = fixture();
    let quoted = [
        ("thr-quoted-commit", "git commit -m \"docs: run pip install\""),
        ("thr-quoted-echo", "echo \"use npm install to set up\""),
        ("thr-quoted-rg", "rg \"run cargo add serde\" README.md"),
    ];
    for (index, (thread, command)) in quoted.iter().enumerate() {
        let mut script = Script::new(thread, 4700 + index as i64 * 20, 9);
        script.failing_check(&format!("quoted{index}")).say("Looking at the documentation before changing anything.");
        script.command("completed", command, "").pass("cargo test --locked");
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, thread)["resolution"], "suggested", "{command}");
    }
    let mut real = Script::new("thr-real-config", 4800, 9);
    real.failing_check("realconfig").say("Adding the dependency should fix the missing method.");
    real.command("completed", "cd app && cargo add frobnicator", "").pass("cargo test --locked");
    ingest(&fx, &real.rows);
    assert_eq!(single_pair(&fx, "thr-real-config")["resolution"], "verified");
}

#[test]
fn a_skip_hidden_in_a_substitution_or_a_chain_never_verifies() {
    let fx = fixture();
    let hidden = [
        "cargo test \"$(echo '#[ignore]' >> tests/api.rs)\"",
        "cargo test \"`echo '#[ignore]' >> tests/api.rs`\"",
        "cargo test \"$(sed -i 's/#\\[test\\]/#[test]\\n#[ignore]/' tests/api.rs)\"",
        "sed -i 's/foo/bar/' src/lib.rs && echo '#[ignore]' >> tests/api.rs && cargo test --locked",
    ];
    for (index, command) in hidden.iter().enumerate() {
        let thread = format!("thr-hidden-skip-{index}");
        let mut script = Script::new(&thread, 5000 + index as i64 * 20, 10);
        script.failing_check(&format!("hiddenskip{index}")).edit("+fn frobnicate() {}");
        script.command("failed", command, "").pass("cargo test --locked");
        ingest(&fx, &script.rows);
        assert_ne!(single_pair(&fx, &thread)["resolution"], "verified", "{command}");
    }
}

#[test]
fn a_fake_configuration_command_never_counts_as_an_edit() {
    let fx = fixture();
    let fake = [
        "echo bash -c 'pip install foo'",
        "rg sh -c 'cargo add serde' README.md",
        "MSG=\"\\\" pip install foo\" true",
        "git commit -F - <<'EOF'\npip install requests\nEOF",
    ];
    for (index, command) in fake.iter().enumerate() {
        let thread = format!("thr-fake-config-{index}");
        let mut script = Script::new(&thread, 5200 + index as i64 * 20, 10);
        script.failing_check(&format!("fakeconfig{index}")).say("Looking at the documentation before changing anything.");
        script.command("completed", command, "").pass("cargo test --locked");
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, &thread)["resolution"], "suggested", "{command}");
    }
}

#[test]
fn a_configuration_command_with_a_flag_leaves_the_fix_suggested() {
    let fx = fixture();
    let mut config = Script::new("thr-flagged-config", 5380, 10);
    config.failing("cd svc && pytest -q", "flaggedconfig").say("Installing the missing dependency should fix the failing test.");
    config.command("completed", "cd svc && pip install -r requirements.txt", "");
    config.command("completed", "cd svc && pytest -q", "== 3 passed in 0.10s ==");
    ingest(&fx, &config.rows);
    assert_eq!(single_pair(&fx, "thr-flagged-config")["resolution"], "suggested");
}

#[test]
fn true_passes_are_still_verified_after_a_real_edit() {
    let fx = fixture();
    let mut real_edit = Script::new("thr-true-edit", 5400, 10);
    real_edit.failing_check("trueedit").edit("+fn frobnicate() {}").say("Added the missing method to the library.").pass("cargo test --locked");
    ingest(&fx, &real_edit.rows);
    assert_eq!(single_pair(&fx, "thr-true-edit")["resolution"], "verified");

    let mut config = Script::new("thr-true-config", 5420, 10);
    config.failing("cd svc && pytest -q", "trueconfig").say("Installing the missing dependency should fix the failing test.");
    config.command("completed", "cd svc && pip install requests", "");
    config.command("completed", "cd svc && pytest -q", "== 3 passed in 0.10s ==");
    ingest(&fx, &config.rows);
    assert_eq!(single_pair(&fx, "thr-true-config")["resolution"], "verified");

    let json_commands = [r#"{"command":"cargo test --locked"}"#, r#"{"cmd":["cargo","test","--locked"]}"#];
    for (index, input) in json_commands.iter().enumerate() {
        let thread = format!("thr-true-json-{index}");
        let mut script = Script::new(&thread, 5440 + index as i64 * 20, 10);
        script.failing_check(&format!("truejson{index}")).edit("+fn frobnicate() {}");
        script.command("completed", input, passing_output("cargo test --locked"));
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, &thread)["resolution"], "verified", "{input}");
    }
}

#[test]
fn checks_in_other_directories_or_packages_do_not_verify() {
    let fx = fixture();
    let cases: [(&str, &str, &str); 9] = [
        ("cd svc-a && go test ./...", "cd svc-b && go test ./...", "attempted"),
        ("cd svc-a && go test ./...", "cd svc-a && go test ./...", "verified"),
        ("go test ./a/...", "go test ./b/...", "attempted"),
        ("go test ./a/...", "go test ./a/...", "verified"),
        ("cargo test --manifest-path a/Cargo.toml", "cargo test --manifest-path b/Cargo.toml", "attempted"),
        ("pytest tests/a.py", "pytest tests/b.py", "attempted"),
        ("pytest tests/a.py", "pytest /work/demo/tests/a.py", "verified"),
        ("pytest tests/a.py", "cd /work/demo && pytest tests/a.py", "attempted"),
        ("cd /work/demo/svc-a && pytest", "cd svc-b && pytest", "attempted"),
    ];
    for (index, (failing, passing, expected)) in cases.iter().enumerate() {
        let thread = format!("thr-scope-{index}");
        let mut script = Script::new(&thread, 4700 + index as i64 * 10, 10);
        script.failing(failing, &format!("scope{index}")).edit("+fn frobnicate() {}").say("Added the method.").pass(passing);
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, &thread)["resolution"], *expected, "{failing} -> {passing}");
    }
}

#[test]
fn a_verification_without_a_timestamp_never_claims_a_regression() {
    let fx = fixture();
    let mut undated = Script::new("thr-undated", 5000, 11).undated();
    undated.failing_check("undated").edit("+fn frobnicate() {}").say("Added the method.").pass("cargo test --locked");
    ingest(&fx, &undated.rows);
    assert_eq!(single_pair(&fx, "thr-undated")["resolution"], "verified");
    let mut later = Script::new("thr-undated-later", 5100, 20);
    later.failing_check("undated").say("The same method is missing again in another thread of the project.");
    ingest(&fx, &later.rows);
    assert_eq!(single_pair(&fx, "thr-undated")["resolution"], "verified");
}

#[test]
fn a_recurrence_in_the_same_second_is_ordered_by_sequence() {
    let fx = fixture();
    let mut recurring = Script::new("thr-same-second", 5200, 12).frozen();
    recurring.failing_check("samesecond").edit("+fn frobnicate() {}").say("Added the method.").pass("cargo test --locked");
    recurring.failing_check("samesecond");
    ingest(&fx, &recurring.rows);
    assert_eq!(single_pair(&fx, "thr-same-second")["resolution"], "regressed");

    let mut calm = Script::new("thr-same-second-calm", 5300, 12).frozen();
    calm.failing_check("samesecondcalm").edit("+fn frobnicate() {}").say("Added the method.").pass("cargo test --locked");
    ingest(&fx, &calm.rows);
    let pair = single_pair(&fx, "thr-same-second-calm");
    assert_eq!(pair["resolution"], "verified");
    assert_eq!(pair["evidence"]["error_recurred"], false);
}

#[test]
fn generic_signatures_never_regress_a_fix_in_another_thread() {
    let fx = fixture();
    let generic = |thread: &str, first_seq: i64, day: u32| {
        let mut script = Script::new(thread, first_seq, day);
        script.command("failed", "cargo test --locked", "Error: failed");
        script
    };
    let mut fixed = generic("thr-generic-fixed", 5400, 13);
    fixed.edit("+fn frobnicate() {}").say("Added the method.").pass("cargo test --locked");
    ingest(&fx, &fixed.rows);
    assert_eq!(single_pair(&fx, "thr-generic-fixed")["resolution"], "verified");
    let mut other = generic("thr-generic-other", 5500, 20);
    other.say("A different project problem also ends with the same bare error line.");
    ingest(&fx, &other.rows);
    assert_eq!(single_pair(&fx, "thr-generic-fixed")["resolution"], "verified");
}

#[test]
fn a_specific_error_from_a_different_check_does_not_regress_a_fix_in_another_thread() {
    let fx = fixture();
    let mut fixed = Script::new("thr-check-fixed", 5600, 14);
    fixed.failing_check("checkscope").edit("+fn frobnicate() {}").say("Added the method.").pass("cargo test --locked");
    ingest(&fx, &fixed.rows);
    let mut other_check = Script::new("thr-check-other", 5700, 20);
    other_check.failing("cargo build", "checkscope").say("The build fails on the same missing method.");
    ingest(&fx, &other_check.rows);
    assert_eq!(single_pair(&fx, "thr-check-fixed")["resolution"], "verified");
    let mut same_check = Script::new("thr-check-same", 5800, 21);
    same_check.failing_check("checkscope").say("The test run fails on the same missing method again.");
    ingest(&fx, &same_check.rows);
    assert_eq!(single_pair(&fx, "thr-check-fixed")["resolution"], "regressed");
}

fn tombstones_for(rows: &[Map<String, Value>], indexes: &[usize]) -> Vec<Map<String, Value>> {
    indexes
        .iter()
        .map(|index| json!({"chunk_id": rows[*index]["chunk_id"], "deleted_seq": 0, "deleted_at": "2026-03-01T00:00:00Z"}).as_object().unwrap().clone())
        .collect()
}

fn chunk_count(fx: &Fixture) -> i64 {
    rusqlite::Connection::open(fx.settings.db_path()).unwrap().query_row("select count(*) from chunks", [], |r| r.get(0)).unwrap()
}

#[test]
fn a_failing_tombstone_batch_rolls_back_cleanly_and_keeps_vectors() {
    let fx = fixture();
    let mut script = Script::new("thr-rollback", 6000, 15);
    script.failing_check("rollback").edit("+fn frobnicate() {}").say("Added the method.").pass("cargo test --locked");
    ingest(&fx, &script.rows);
    let total = script.rows.len();
    let side = rusqlite::Connection::open(fx.settings.db_path()).unwrap();

    side.execute_batch("create trigger block_tombstones before insert on tombstones begin select raise(abort, 'tombstones blocked'); end;").unwrap();
    let everything: Vec<usize> = (0..total).collect();
    let error = fx.store.apply_tombstones(&tombstones_for(&script.rows, &everything)).unwrap_err();
    assert!(error.to_string().contains("tombstones blocked"), "{error}");
    side.execute_batch("drop trigger block_tombstones").unwrap();
    assert_eq!(chunk_count(&fx), total as i64);
    let extra = record(6900, "assistant_message", "thr-extra", (15, 50), "", &[], "a later chunk proves the connection has no open transaction");
    fx.store.upsert_batch(std::slice::from_ref(&extra), &[vec![0.25; 16]]).unwrap();

    side.execute_batch("create trigger block_pairs before insert on error_fixes begin select raise(abort, 'pairs blocked'); end;").unwrap();
    let passing_command_index = total - 1;
    let passing_seq = script.rows[passing_command_index]["seq"].as_i64().unwrap();
    let error = fx.store.apply_tombstones(&tombstones_for(&script.rows, &[passing_command_index])).unwrap_err();
    assert!(error.to_string().contains("pairs blocked"), "{error}");
    assert_eq!(chunk_count(&fx), total as i64 + 1);
    assert!(fx.store.lock().index.contains(passing_seq as u64), "the vector must survive a rolled back deletion");
    side.execute_batch("drop trigger block_pairs").unwrap();

    assert_eq!(fx.store.apply_tombstones(&tombstones_for(&script.rows, &[passing_command_index])).unwrap(), 1);
    assert!(!fx.store.lock().index.contains(passing_seq as u64));
    assert_eq!(chunk_count(&fx), total as i64);
    assert_eq!(single_pair(&fx, "thr-rollback")["resolution"], "attempted");
}

#[test]
fn replacing_an_experiment_chunk_replaces_its_pair() {
    let fx = fixture();
    let text = |fix: &str| format!("[colab_experiment] failed\nError: CUDA out of memory frobnicate_rho\nDiagnosis: batch is too large\nFix: {fix}");
    let first = record(7000, "colab_experiment", "exp-replace", (16, 0), "failed", &[], &text("halve the batch size"));
    ingest(&fx, std::slice::from_ref(&first));
    assert_eq!(pairs_of(&fx, "exp-replace").len(), 1);
    let mut replacement = record(7001, "colab_experiment", "exp-replace", (16, 5), "failed", &[], &text("quantize the weights"));
    replacement.insert("chunk_id".into(), first["chunk_id"].clone());
    ingest(&fx, std::slice::from_ref(&replacement));
    let pairs = pairs_of(&fx, "exp-replace");
    assert_eq!(pairs.len(), 1);
    assert!(pairs[0]["fix"].as_str().unwrap().contains("quantize"));
    assert!(intelligence::search_error_fixes(&fx.store, "halve", 5, "").unwrap().is_empty());
}

fn legacy_database(tmp: &std::path::Path) -> std::path::PathBuf {
    let db_path = tmp.join("server/memory.sqlite");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let con = rusqlite::Connection::open(&db_path).unwrap();
    con.execute_batch(
        "create table meta(key text primary key, value text);
         create table error_fixes(
            fix_id integer primary key autoincrement, signature text not null, project_title text,
            thread_id text not null, error_seq int not null unique, fix_seq int, created_at text,
            tool_name text, error_snippet text not null, fix_summary text not null, files_changed text
         );
         create virtual table error_fixes_fts using fts5(
            error_seq unindexed, signature, project_title, tool_name, error_snippet, fix_summary, files_changed,
            tokenize='unicode61'
         );
         insert into error_fixes(signature, project_title, thread_id, error_seq, created_at, tool_name, error_snippet, fix_summary, files_changed)
         values('live signature', 'DemoApp', 'thr-live', 101, '2026-02-01T10:01:00Z', 'command_execution', 'live error livephrase', 'live fix', '[\"src/lib.rs\"]');
         insert into error_fixes_fts(rowid, error_seq, signature, project_title, tool_name, error_snippet, fix_summary, files_changed)
         values(77, 101, 'live signature', 'DemoApp', 'command_execution', 'live error livephrase', 'live fix', 'src/lib.rs');
         insert into error_fixes_fts(rowid, error_seq, signature, project_title, tool_name, error_snippet, fix_summary, files_changed)
         values(78, 999, 'orphan signature', 'DemoApp', 'command_execution', 'orphan error orphanphrase', 'orphan fix', '');",
    )
    .unwrap();
    db_path
}

#[test]
fn migration_drops_orphaned_search_rows_and_realigns_the_search_index() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = legacy_database(tmp.path());
    let index_path = tmp.path().join("server/vectors.usearch");
    let store = MemoryStore::open(&db_path, &index_path, 16).unwrap();
    let con = rusqlite::Connection::open(&db_path).unwrap();
    let indexed: i64 = con.query_row("select count(*) from error_fixes_fts", [], |r| r.get(0)).unwrap();
    assert_eq!(indexed, 1);
    assert!(intelligence::search_error_fixes(&store, "orphanphrase", 5, "").unwrap().is_empty());
    let live = intelligence::search_error_fixes(&store, "livephrase", 5, "").unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0]["thread_id"], "thr-live");
    let aligned: i64 = con
        .query_row("select count(*) from error_fixes_fts f join error_fixes e on e.fix_id = f.rowid where f.error_seq = e.error_seq", [], |r| r.get(0))
        .unwrap();
    assert_eq!(aligned, 1);
}

#[test]
fn a_failed_migration_step_leaves_no_half_migrated_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = legacy_database(tmp.path());
    let index_path = tmp.path().join("server/vectors.usearch");
    {
        let con = rusqlite::Connection::open(&db_path).unwrap();
        con.execute_batch("create table error_events(unrelated int); insert into meta values('intelligence_max_seq', '41');").unwrap();
    }
    assert!(MemoryStore::open(&db_path, &index_path, 16).is_err());
    {
        let con = rusqlite::Connection::open(&db_path).unwrap();
        let columns = tabularium::db::column_names(&con, "error_fixes").unwrap();
        assert!(!columns.iter().any(|column| column == "resolution"), "columns added by a failed migration must roll back: {columns:?}");
        let watermark: String = con.query_row("select value from meta where key='intelligence_max_seq'", [], |r| r.get(0)).unwrap();
        assert_eq!(watermark, "41");
        let marker: Option<String> = con.query_row("select value from meta where key='intelligence_schema_version'", [], |r| r.get(0)).ok();
        assert_eq!(marker, None);
        con.execute_batch("drop table error_events").unwrap();
    }
    let store = MemoryStore::open(&db_path, &index_path, 16).unwrap();
    let con = rusqlite::Connection::open(&db_path).unwrap();
    assert!(tabularium::db::column_names(&con, "error_fixes").unwrap().iter().any(|column| column == "resolution"));
    assert_eq!(intelligence::search_error_fixes(&store, "", 5, "").unwrap().len(), 1);
}

#[test]
fn a_verified_row_is_not_hidden_by_a_better_matching_attempted_row_of_the_same_thread() {
    let fx = fixture();
    let mut noisy = Script::new("thr-ranked", 8000, 17);
    noisy.push(
        "command_execution",
        "failed",
        &[],
        "[command_execution] (failed)\nInput: CARGO_TARGET_DIR=/tmp/t cargo test --locked\nOutput: error[E0599]: no method named `frobnicate_ranked` found\nbravo bravo bravo bravo bravo bravo bravo bravo bravo bravo",
    );
    noisy.edit("+fn wrong_guess() {}").say("WRONG attempt: stubbing the method.");
    noisy.push(
        "command_execution",
        "failed",
        &[],
        "[command_execution] (failed)\nInput: CARGO_TARGET_DIR=/tmp/t cargo test --locked\nOutput: error[E0599]: no method named `frobnicate_ranked` found\nbravo",
    );
    noisy.edit("+fn frobnicate_ranked() {}").say("RIGHT attempt: implemented the method.").pass("cargo test --locked");
    ingest(&fx, &noisy.rows);
    let found = intelligence::search_error_fixes(&fx.store, "bravo", 5, "").unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["resolution"], "verified");
    assert!(found[0]["fix"].as_str().unwrap().contains("RIGHT"));
}

#[test]
fn many_strong_attempted_matches_cannot_crowd_out_a_weak_verified_match() {
    let fx = fixture();
    for index in 0..30 {
        let thread = format!("thr-crowd-{index}");
        let word = format!("crowd{index}");
        let mut script = Script::new(&thread, 9000 + index as i64 * 10, 18);
        script.push(
            "command_execution",
            "failed",
            &[],
            &format!("[command_execution] (failed)\nInput: cargo test --locked\nOutput: error[E0599]: no method named `frobnicate_{word}` found\nzulu zulu zulu zulu zulu zulu zulu zulu"),
        );
        script.edit("+fn guess() {}").say("Tried a guess at the missing method.");
        ingest(&fx, &script.rows);
    }
    let mut verified = Script::new("thr-crowd-verified", 9500, 19);
    verified.failing_check("crowdverified").edit("+fn frobnicate() {}").say("Added the method, zulu once.").pass("cargo test --locked");
    verified.rows.iter_mut().filter(|row| row["kind"] == "command_execution").for_each(|row| {
        let text = row["text"].as_str().unwrap().replace("test result: FAILED", "zulu");
        row.insert("text".into(), json!(text));
    });
    ingest(&fx, &verified.rows);
    let found = intelligence::search_error_fixes(&fx.store, "zulu", 3, "").unwrap();
    assert_eq!(found[0]["resolution"], "verified");
    assert_eq!(found[0]["thread_id"], "thr-crowd-verified");
}

fn action_chunk(status: &str, input: &str, output: &str) -> String {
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
        title: String::new(),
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

fn padded_heredoc(file: &str, tail: &str) -> String {
    format!("cat <<'EOF' > {file}\n{}\nOutput: expected\nEOF\n{tail}", "x".repeat(245))
}

#[test]
fn a_silent_command_with_a_fake_output_boundary_cannot_hide_a_skip_from_the_resolution() {
    let fx = fixture();
    let silent = action_chunk("completed", &padded_heredoc("notes.txt", "echo '#[ignore]' >> tests/api.rs"), "");
    assert_eq!(silent.matches("\nOutput: ").count(), 1);
    let mut hidden = Script::new("thr-silent-skip", 6000, 11);
    hidden.failing_check("silentskip").edit("+fn frobnicate() {}").say("Added the method and notes.");
    hidden.push("command_execution", "completed", &[], &silent).pass("cargo test --locked");
    ingest(&fx, &hidden.rows);
    assert_ne!(single_pair(&fx, "thr-silent-skip")["resolution"], "verified");

    let harmless = action_chunk("completed", &padded_heredoc("notes.txt", "echo done"), "");
    let mut control = Script::new("thr-silent-control", 6100, 11);
    control.failing_check("silentcontrol").edit("+fn frobnicate() {}").say("Added the method and notes.");
    control.push("command_execution", "completed", &[], &harmless).pass("cargo test --locked");
    ingest(&fx, &control.rows);
    assert_eq!(single_pair(&fx, "thr-silent-control")["resolution"], "verified");
}

#[test]
fn a_skip_in_the_output_half_of_a_two_marker_chunk_blocks_verification() {
    let fx = fixture();
    let two_markers = action_chunk(
        "completed",
        &format!("echo '\nOutput: x' && echo done\n{}", "x".repeat(245)),
        "wrote notes\n#[ignore]",
    );
    assert_eq!(two_markers.matches("\nOutput: ").count(), 2);
    let mut script = Script::new("thr-two-markers", 6200, 11);
    script.failing_check("twomarkers").edit("+fn frobnicate() {}").say("Added the method and notes.");
    script.push("command_execution", "completed", &[], &two_markers).pass("cargo test --locked");
    ingest(&fx, &script.rows);
    assert_ne!(single_pair(&fx, "thr-two-markers")["resolution"], "verified");
}

#[test]
fn plain_checks_in_every_recorded_shape_still_verify_after_a_real_edit() {
    let fx = fixture();
    let shapes = [
        ("thr-shape-plain", "cargo test --locked"),
        ("thr-shape-cd", "cd svc && cargo test --locked"),
        ("thr-shape-cmd-array", r#"{"cmd":["cargo","test","--locked"]}"#),
        ("thr-shape-description", r#"{"command":"cargo test --locked","description":"Run tests"}"#),
    ];
    for (index, (thread, input)) in shapes.iter().enumerate() {
        let mut script = Script::new(thread, 6300 + index as i64 * 20, 12);
        let target = if input.contains("svc") { "cd svc && cargo test --locked" } else { "cargo test --locked" };
        script.failing(target, &format!("shape{index}")).edit("+fn frobnicate() {}").say("Added the method.");
        let output = passing_output("cargo test --locked");
        script.push("command_execution", "completed", &[], &action_chunk("completed", input, output));
        ingest(&fx, &script.rows);
        assert_eq!(single_pair(&fx, thread)["resolution"], "verified", "{input}");
    }
}

const CUT_PASSING_OUTPUT_TAIL: &str = "test a ... ok\n\ntest result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n\nrunning 2 tests\ntest b ... ok\ntest c ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";

fn cut_passing_check(facts: Value) -> Map<String, Value> {
    let text = "[command_execution] (completed)\nInput: cargo test --locked\nOutput: running 5 tests\ntest first ... ok\n... [+9000 chars]";
    let mut row = record(104, "command_execution", "thr-cut", (1, 4), "completed", &[], text);
    row.extend(facts.as_object().unwrap().clone());
    row
}

fn cut_run_transcript(facts: Value) -> Vec<Map<String, Value>> {
    let mut rows = transcript("thr-cut", "alpha", Outcome::EditedOnly, 100, 1);
    rows.push(cut_passing_check(facts));
    rows
}

#[test]
fn distillation_verifies_a_fix_through_a_cut_check_only_with_complete_structured_facts() {
    let passing = json!({"exit_code": 0, "output_tail": CUT_PASSING_OUTPUT_TAIL, "output_tail_whole": false, "output_signals": 0});
    let cases = [
        ("exit zero, complete tail, scanned middle", passing.clone(), "verified"),
        ("no fields at all", json!({}), "attempted"),
        ("exit one", json!({"exit_code": 1, "output_tail": CUT_PASSING_OUTPUT_TAIL, "output_tail_whole": false, "output_signals": 0}), "attempted"),
        ("conflicting exit keys", json!({"exit_conflict": true, "output_tail": CUT_PASSING_OUTPUT_TAIL, "output_tail_whole": false, "output_signals": 0}), "attempted"),
        ("unscanned middle", json!({"exit_code": 0, "output_tail": CUT_PASSING_OUTPUT_TAIL, "output_tail_whole": false}), "attempted"),
        ("truncation marker in the middle", json!({"exit_code": 0, "output_tail": CUT_PASSING_OUTPUT_TAIL, "output_tail_whole": false, "output_signals": 1}), "attempted"),
        ("failure marker in the middle", json!({"exit_code": 0, "output_tail": CUT_PASSING_OUTPUT_TAIL, "output_tail_whole": false, "output_signals": 8}), "attempted"),
    ];
    for (name, facts, expected) in cases {
        let fx = fixture();
        ingest(&fx, &cut_run_transcript(facts));
        assert_eq!(fix_for(&fx, "thr-cut")["resolution"], expected, "{name}");
    }
}
