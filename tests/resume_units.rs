#![cfg(feature = "server")]

use serde_json::{json, Map, Value};
use std::sync::Arc;
use tabularium::compact::{self, CapPolicy, DropEnd};
use tabularium::check_evidence::{self, CheckRun, CommandRun};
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

fn is_check_input(input: &str) -> bool {
    let chunk = format!("[command_execution] (completed)\nInput: {input}\nOutput: ");
    check_evidence::parse_command_chunk(&chunk).and_then(|parsed| check_evidence::identify(&parsed.command, "")).is_some()
}

#[test]
fn only_commands_whose_program_is_a_check_count_as_checks() {
    let checks = [
        ("cargo test --locked", true),
        ("cd /repo && FOO=bar nice -n 10 cargo build 2>&1 | tail -3", true),
        ("ionice -c 3 nice cargo check", true),
        ("pnpm run lint", false),
        ("yarn test --watch=false", false),
        ("go test ./... && go vet ./...", true),
        ("bash -lc 'cd x && make test'", false),
        ("{\"command\": \"cargo test\"}", true),
        ("{\"cmd\": [\"bash\", \"-lc\", \"cd x && cargo test --locked\"]}", false),
        ("rg \"cargo test\" README.md", false),
        ("git commit -m 'fix cargo test'", false),
        ("cat Cargo.toml | grep test", false),
        ("cargo run --release", false),
        ("npm install", false),
        ("grep -rn \"pytest\" docs/ && ls", false),
        ("", false),
    ];
    for (command, expected) in checks {
        assert_eq!(is_check_input(command), expected, "{command}");
    }
}

#[test]
fn a_line_that_names_a_check_tool_outside_quotes_gets_an_opaque_identity_only() {
    for command in [
        "cargo +nightly clippy --all-targets -- -D warnings",
        "/usr/local/bin/pytest -q tests",
        "python3 -m mypy src",
        "npx tsc --noEmit",
        "uv run ruff check .",
        "echo cargo test",
        "ruff format .",
    ] {
        assert!(is_check_input(command), "{command}");
        let verdict = check_evidence::evaluate(&CommandRun { command, status: "completed", output: "ok", workspace_root: "" });
        assert_eq!(verdict, CheckRun::Unproven(check_evidence::Unproven::UnsupportedShape), "{command}");
    }
}

fn verdict(command: &str, status: &str, output: &str) -> &'static str {
    let run = check_evidence::evaluate(&CommandRun { command, status, output, workspace_root: "" });
    match &run {
        CheckRun::NotACheck => "not_a_check",
        CheckRun::Passed { .. } => "passed",
        other if other.shows_failure() => "failed",
        _ => "unproven",
    }
}

#[test]
fn a_check_passes_only_when_the_shared_oracle_proves_it() {
    let cases = [
        ("cargo test", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed", "passed"),
        ("cargo test", "completed", "running 3 tests\ntest result: ok. 3 passed; 0 failed\n... [+4000 chars]", "unproven"),
        ("cargo test", "completed", "running 40 tests\ntest a ... ok\n... [+9000 chars]", "unproven"),
        ("cargo test", "completed", "Compiling x\nFinished `test` profile", "unproven"),
        ("cargo build", "completed", "Finished `dev` profile", "passed"),
        ("cargo build", "completed", "error[E0432]: unresolved import", "failed"),
        ("cargo build", "completed", "Finished `dev` profile\nerror: could not compile `x`", "failed"),
        ("tsc --noEmit", "completed", "a.ts(1,1): error TS1005: ';' expected.", "failed"),
        ("tsc", "completed", "a.ts(1,1): error TS1005: ';' expected.", "unproven"),
        ("tsc", "completed", "", "unproven"),
        ("tsc", "completed", "Exit code 0", "unproven"),
        ("tsc --noEmit", "completed", "Command exited with code 0.\n\nNo output from the command.", "passed"),
        ("go test ./...", "completed", "ok  \texample.com/pkg\t0.1s", "passed"),
        ("go test ./...", "completed", "--- FAIL: TestX\nFAIL\texample.com/pkg\t0.1s", "failed"),
        ("mypy .", "completed", "Success: no issues found in 3 source files", "unproven"),
        ("mypy .", "completed", "Command exited with code 0.\n\nCommand output:\nSuccess: no issues found in 3 source files", "passed"),
        ("mypy .", "completed", "a.py:3: error: bad", "failed"),
        ("ruff check .", "completed", "All checks passed!", "unproven"),
        ("ruff check .", "completed", "Command exited with code 0.\n\nCommand output:\nAll checks passed!", "passed"),
        ("eslint .", "completed", "\u{2716} 3 problems (3 errors, 0 warnings)", "not_a_check"),
        ("pytest", "completed", "== 2 failed, 5 passed in 0.3s ==", "failed"),
        ("pytest", "completed", "== 7 passed in 0.3s ==", "passed"),
        ("pytest", "failed", "7 passed", "failed"),
        ("pytest", "in_progress", "", "unproven"),
        ("pytest", "completed", "7 passed\nExit code 1", "failed"),
        ("cargo test", "completed", "test result: ok. 3 passed\nthread 'x' panicked at src/a.rs:1", "failed"),
        ("ls", "completed", "test result: ok.", "not_a_check"),
    ];
    for (command, status, output, expected) in cases {
        assert_eq!(verdict(command, status, output), expected, "{command} [{status}] {output}");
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
    let store = Arc::new(MemoryStore::open(&settings.db_path(), &settings.index_path(), 16, settings.concurrent_searches()).unwrap());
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
