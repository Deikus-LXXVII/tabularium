#![cfg(feature = "server")]

use serde_json::{json, Map, Value};
use std::sync::Arc;
use tabularium::compact::{self, CapPolicy, DropEnd};
use tabularium::server::checks::{assess, check_tool, CheckOutcome, CheckTool};
use tabularium::server::config::Settings;
use tabularium::server::embedder::Embedder;
use tabularium::server::resume::{build_resume, ResumeRequest};
use tabularium::server::store::MemoryStore;
use tabularium::server::worker::SyncWorker;
use tabularium::zstd_compat;

struct DummyEmbedder;

impl Embedder for DummyEmbedder {
    fn embed_passages(&self, records: &[Map<String, Value>]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(records.iter().map(|_| tabularium::server::embedder::truncate_and_normalize(vec![1.0; 16], 16)).collect())
    }

    fn embed_query(&self, _query: &str) -> anyhow::Result<Vec<f32>> {
        Ok(tabularium::server::embedder::truncate_and_normalize(vec![1.0; 16], 16))
    }
}

#[test]
fn only_commands_whose_program_is_a_check_count_as_checks() {
    let checks = [
        ("cargo test --locked", Some(CheckTool::CargoTest)),
        ("cargo +nightly clippy --all-targets -- -D warnings", Some(CheckTool::CargoBuild)),
        ("cd /repo && FOO=bar nice -n 10 cargo build 2>&1 | tail -3", Some(CheckTool::CargoBuild)),
        ("ionice -c 3 nice cargo check", Some(CheckTool::CargoBuild)),
        ("/usr/local/bin/pytest -q tests", Some(CheckTool::Pytest)),
        ("python3 -m mypy src", Some(CheckTool::Mypy)),
        ("npx tsc --noEmit", Some(CheckTool::Tsc)),
        ("pnpm run lint", Some(CheckTool::JavaScriptScript)),
        ("yarn test --watch=false", Some(CheckTool::JavaScriptScript)),
        ("go test ./... && go vet ./...", Some(CheckTool::GoTest)),
        ("bash -lc 'cd x && make test'", Some(CheckTool::Make)),
        ("uv run ruff check .", Some(CheckTool::Ruff)),
        ("{\"command\": \"cargo test\"}", Some(CheckTool::CargoTest)),
        ("{\"cmd\": [\"bash\", \"-lc\", \"cd x && cargo test --locked\"]}", Some(CheckTool::CargoTest)),
        ("rg \"cargo test\" README.md", None),
        ("echo cargo test", None),
        ("git commit -m 'fix cargo test'", None),
        ("cat Cargo.toml | grep test", None),
        ("cargo run --release", None),
        ("npm install", None),
        ("ruff format .", None),
        ("grep -rn \"pytest\" docs/ && ls", None),
        ("", None),
    ];
    for (command, expected) in checks {
        assert_eq!(check_tool(command), expected, "{command}");
    }
}

#[test]
fn a_check_passes_only_with_explicit_success_evidence() {
    let cases = [
        ("cargo test", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed", Some(CheckOutcome::Passed)),
        ("cargo test", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed\n... [+4000 chars]", Some(CheckOutcome::Unknown)),
        ("cargo test", "completed", "Compiling x\nFinished `test` profile", Some(CheckOutcome::Unknown)),
        ("cargo build", "completed", "Finished `dev` profile", Some(CheckOutcome::Passed)),
        ("cargo build", "completed", "error[E0432]: unresolved import", Some(CheckOutcome::Failed)),
        ("cargo build", "completed", "Finished `dev` profile\nerror: could not compile `x`", Some(CheckOutcome::Failed)),
        ("tsc", "completed", "a.ts(1,1): error TS1005: ';' expected.", Some(CheckOutcome::Failed)),
        ("tsc", "completed", "", Some(CheckOutcome::Unknown)),
        ("tsc", "completed", "Exit code 0", Some(CheckOutcome::Passed)),
        ("go test ./...", "completed", "ok  \texample.com/pkg\t0.1s", Some(CheckOutcome::Passed)),
        ("go test ./...", "completed", "--- FAIL: TestX\nFAIL\texample.com/pkg\t0.1s", Some(CheckOutcome::Failed)),
        ("mypy .", "completed", "Success: no issues found in 3 source files", Some(CheckOutcome::Passed)),
        ("mypy .", "completed", "a.py:3: error: bad", Some(CheckOutcome::Failed)),
        ("ruff check .", "completed", "All checks passed!", Some(CheckOutcome::Passed)),
        ("eslint .", "completed", "✖ 3 problems (3 errors, 0 warnings)", Some(CheckOutcome::Failed)),
        ("pytest", "completed", "== 2 failed, 5 passed in 0.3s ==", Some(CheckOutcome::Failed)),
        ("pytest", "completed", "== 7 passed in 0.3s ==", Some(CheckOutcome::Passed)),
        ("pytest", "failed", "7 passed", Some(CheckOutcome::Failed)),
        ("pytest", "in_progress", "", None),
        ("ls", "completed", "test result: ok.", None),
    ];
    for (command, status, output, expected) in cases {
        assert_eq!(assess(command, status, output), expected, "{command} [{status}] {output}");
    }
}

#[test]
fn protected_fields_survive_a_cap_that_the_removable_fields_cannot_meet() {
    let value = json!({
        "project": "P",
        "since_seq": 3,
        "next_seq": 42,
        "generation": "gen-1",
        "matched_projects": (0..40).map(|i| format!("project-{i:02}-{}", "x".repeat(60))).collect::<Vec<_>>(),
        "omitted": {"completed": 12},
        "completed": [],
    });
    let capped = compact::enforce_byte_cap_with(
        value,
        300,
        &CapPolicy {
            droppable: &[("completed", DropEnd::Front), ("matched_projects", DropEnd::Back)],
            clippable: &["project"],
            removable: &["matched_projects", "omitted"],
            protected: &["project", "since_seq", "next_seq", "generation", "truncated"],
        },
    );
    assert!(serde_json::to_string(&capped).unwrap().len() <= 300);
    assert_eq!(capped["next_seq"], 42);
    assert_eq!(capped["since_seq"], 3);
    assert_eq!(capped["project"], "P");
    assert_eq!(capped["truncated"], true);

    let no_removal = compact::enforce_byte_cap_with(
        json!({"project": "P", "next_seq": 42, "since_seq": null, "stuck": "z".repeat(900)}),
        200,
        &CapPolicy { droppable: &[], clippable: &[], removable: &[], protected: &["project", "since_seq", "next_seq", "truncated"] },
    );
    assert!(serde_json::to_string(&no_removal).unwrap().len() <= 200);
    assert_eq!(no_removal["next_seq"], 42);
    assert!(no_removal.get("stuck").is_none());
}

#[test]
fn a_capped_scan_resumes_from_the_last_scanned_row_and_covers_every_row_once() {
    let tmp = tempfile::tempdir().unwrap();
    let chunks = tmp.path().join("sync/chunks");
    std::fs::create_dir_all(&chunks).unwrap();
    let mut settings = Settings::from_env();
    settings.data_dir = tmp.path().join("server");
    settings.chunks_dir_override = Some(chunks);
    settings.vector_dim = 16;
    settings.rclone_remote = String::new();
    let store = Arc::new(MemoryStore::open(&settings.db_path(), &settings.index_path(), 16).unwrap());
    let embedder: Arc<dyn Embedder> = Arc::new(DummyEmbedder);

    let records: Vec<Value> = (0..60)
        .map(|index| {
            json!({"seq": 100 + index, "chunk_id": format!("chunk:{index}"), "content_sha256": format!("h{index}"), "kind": "assistant_message",
                   "thread_id": "pager", "project_title": "Pager", "run_id": "run-1", "provider": "demo", "model": "demo-model",
                   "text": format!("Done. Verified: item number {index} shipped."), "created_at": format!("2026-02-01T10:{:02}:00Z", index)})
        })
        .collect();
    let dir = settings.chunks_dir().join("gen-20260101T000000Z-000001/2026-02-01");
    std::fs::create_dir_all(&dir).unwrap();
    let body: String = records.iter().map(|record| record.to_string()).collect::<Vec<_>>().join("\n");
    std::fs::write(dir.join("chunks-00001.jsonl.zst"), zstd_compat::compress(body.as_bytes(), 3).unwrap()).unwrap();
    SyncWorker::new(settings.clone(), Arc::clone(&store), embedder).ingest_once(true).unwrap();

    let request = |since_seq: Option<i64>| ResumeRequest {
        project: "Pager".into(),
        since_seq,
        thread_id: String::new(),
        limit: 50,
        max_bytes: 32000,
        scan_limit: 25,
    };
    let mut cursor = 0i64;
    let mut seen_seqs = Vec::new();
    let mut pages = 0;
    loop {
        let page = build_resume(&store, &request(Some(cursor))).unwrap();
        let completed: Vec<i64> = page["completed"].as_array().unwrap().iter().map(|item| item["seq"].as_i64().unwrap()).collect();
        seen_seqs.extend(completed.iter().copied());
        pages += 1;
        let next = page["next_seq"].as_i64().unwrap();
        if completed.is_empty() {
            assert_eq!(next, cursor);
            break;
        }
        assert_eq!(next, *completed.last().unwrap(), "the cursor must stop at the last scanned row: {page}");
        if next < 159 {
            assert_eq!(page["truncated"], true, "a capped scan must say so: {page}");
        }
        cursor = next;
        assert!(pages < 10);
    }
    assert_eq!(seen_seqs, (100..160).collect::<Vec<i64>>());
    assert_eq!(pages, 4);

    let newest = build_resume(&store, &request(None)).unwrap();
    assert_eq!(newest["next_seq"], 159);
    assert_eq!(newest["completed"].as_array().unwrap().len(), 25);
    assert_eq!(newest["completed"][24]["seq"], 159);
    assert_eq!(newest["truncated"], true);
}
