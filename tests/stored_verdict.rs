use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tabularium::check_evidence::{CheckRun, ORACLE_RULES_VERSION};
use tabularium::config::DbSource;
use tabularium::mirror::{self, RunOptions};
use tabularium::storage::walk_files;
use tabularium::stored_verdict::{StoredVerdict, VERDICT_COLUMNS};
use tabularium::zstd_compat;

const WORKSPACE: &str = "/work/demo";
const PROJECT: &str = "DemoProject";
const CARGO_TEST: &str = "cargo test --locked";
const PINNED_ORACLE: (i64, &str) = (5, "831a42c35d577efd42718574eaa48af38ef2d0aedba1f696bb427c581d6b256b");

struct Command {
    item: String,
    thread: String,
    kind: &'static str,
    status: &'static str,
    payload: Value,
}

fn command(item: &str, status: &'static str, payload: Value) -> Command {
    Command { item: item.to_string(), thread: format!("thread-{item}"), kind: "command_execution", status, payload }
}

impl Command {
    fn of_kind(mut self, kind: &'static str) -> Self {
        self.kind = kind;
        self
    }

    fn in_thread(mut self, thread: &str) -> Self {
        self.thread = thread.to_string();
        self
    }
}

fn run_payload(input: &str, output: &str, extra: Value) -> Value {
    let mut payload = json!({"input": input, "output": output, "title": "run"});
    if let (Value::Object(target), Value::Object(more)) = (&mut payload, extra) {
        target.extend(more);
    }
    payload
}

struct Archive {
    _tmp: tempfile::TempDir,
    source: PathBuf,
    root: PathBuf,
    records: Vec<Map<String, Value>>,
}

fn source_database(path: &Path, commands: &[Command]) {
    let con = Connection::open(path).unwrap();
    con.execute_batch(
        "create table projection_projects(project_id text primary key, title text, workspace_root text, created_at text, updated_at text, deleted_at text);
         create table orchestration_v2_projection_threads(thread_id text primary key, project_id text, title text, default_provider text, provider_instance_id text, runtime_mode text, interaction_mode text, branch text, worktree_path text, payload_json text, created_at text, updated_at text, archived_at text, deleted_at text);
         create table orchestration_v2_projection_runs(run_id text primary key, thread_id text, provider_instance_id text, status text, payload_json text, requested_at text, completed_at text, ordinal int);
         create table orchestration_v2_projection_messages(message_id text primary key, thread_id text, run_id text, role text, payload_json text, created_at text, updated_at text);
         create table orchestration_v2_projection_turn_items(turn_item_id text primary key, thread_id text, run_id text, type text, status text, payload_json text, updated_at text);
         create table orchestration_v2_projection_subagents(subagent_id text primary key, thread_id text, child_thread_id text, run_id text, provider text, status text, started_at text, completed_at text, payload_json text);",
    )
    .unwrap();
    con.execute(
        "insert into projection_projects values('p1', ?, ?, '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z', null)",
        params![PROJECT, WORKSPACE],
    )
    .unwrap();
    add_turn_items(&con, commands);
}

fn add_thread(con: &Connection, thread: &str) {
    con.execute(
        "insert or ignore into orchestration_v2_projection_threads values(?,'p1','Thread','demo','pi1','auto','default','main',null,'{}','2026-12-01T00:00:00Z','2026-12-01T00:00:00Z',null,null)",
        [thread],
    )
    .unwrap();
}

fn add_turn_items(con: &Connection, commands: &[Command]) {
    for (index, command) in commands.iter().enumerate() {
        add_thread(con, &command.thread);
        con.execute(
            "insert into orchestration_v2_projection_turn_items values(?,?,'run0',?,?,?,?)",
            params![command.item, command.thread, command.kind, command.status, command.payload.to_string(), format!("2026-12-01T10:{:02}:00Z", index % 60)],
        )
        .unwrap();
    }
}

fn add_message(con: &Connection, message_id: &str, thread: &str, role: &str, text: &str) {
    add_thread(con, thread);
    con.execute(
        "insert into orchestration_v2_projection_messages values(?,?,'run0',?,?,'2026-12-01T11:00:00Z','2026-12-01T11:00:00Z')",
        params![message_id, thread, role, json!({"text": text}).to_string()],
    )
    .unwrap();
}

fn exported_records(root: &Path) -> Vec<Map<String, Value>> {
    let mut records = Vec::new();
    for path in walk_files(&root.join("sync").join("chunks")) {
        if path.to_string_lossy().contains("tombstones") {
            continue;
        }
        let body = String::from_utf8(zstd_compat::read_all(&path).unwrap()).unwrap();
        records.extend(body.lines().map(|line| serde_json::from_str::<Value>(line).unwrap().as_object().cloned().unwrap()));
    }
    records.sort_by_key(|record| record["seq"].as_i64().unwrap());
    records
}

fn archive(commands: &[Command]) -> Archive {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("statev2.sqlite");
    source_database(&source, commands);
    let root = tmp.path().join("archive");
    let mut archive = Archive { _tmp: tmp, source, root, records: Vec::new() };
    archive.sync();
    archive
}

impl Archive {
    fn sync(&mut self) {
        let opts = RunOptions {
            file_sources: Vec::new(),
            db_sources: vec![DbSource::new("t3code", &self.source, &["projection_*", "orchestration_v2_projection_*"])],
            update_catalog: true,
            redact_ingest: true,
        };
        mirror::run(&self.root, &opts).unwrap_or_else(|err| panic!("run failed: {err}"));
        self.records = exported_records(&self.root);
    }

    fn source(&self) -> Connection {
        Connection::open(&self.source).unwrap()
    }

    fn catalog(&self) -> Connection {
        Connection::open(self.root.join("catalog.sqlite")).unwrap()
    }

    fn catalog_seqs(&self) -> Vec<(String, i64)> {
        let catalog = self.catalog();
        let mut statement = catalog.prepare("select chunk_id, seq from memory_chunks order by seq").unwrap();
        let seqs = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
        seqs
    }

    fn mark_backed_up(&self) {
        for path in walk_files(&self.root.join("sync").join("chunks")) {
            if path.to_string_lossy().ends_with(".jsonl.zst") {
                std::fs::remove_file(path).unwrap();
            }
        }
        let index = Connection::open(self.root.join("index.sqlite")).unwrap();
        index
            .execute("insert or replace into remote_files values('sync/chunks/uploaded.jsonl.zst', 'remote:sync/chunks/uploaded.jsonl.zst', 1, 0)", [])
            .unwrap();
    }

    fn parts(&self, item: &str) -> Vec<Map<String, Value>> {
        let parts: Vec<_> = self.records.iter().filter(|record| record["item_id"] == item).cloned().collect();
        assert!(!parts.is_empty(), "no exported chunk for {item}");
        parts
    }
}

fn cargo_test_run(binaries: usize, failing_binary: Option<usize>) -> String {
    let mut text = String::from("   Compiling demo v0.1.0 (/work/demo)\n    Finished `test` profile [unoptimized + debuginfo] target(s) in 1.20s\n");
    for binary in 0..binaries {
        text.push_str(&format!("     Running tests/suite_{binary}.rs (target/debug/deps/suite_{binary}-0a1b2c)\n\nrunning 12 tests\n"));
        for case in 0..12 {
            let outcome = if failing_binary == Some(binary) && case == 5 { "FAILED" } else { "ok" };
            text.push_str(&format!("test suite_{binary}::case_number_{case} ... {outcome}\n"));
        }
        if failing_binary == Some(binary) {
            text.push_str("\nfailures:\n    case_number_5\n\ntest result: FAILED. 11 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n");
        } else {
            text.push_str("\ntest result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n");
        }
    }
    text
}

fn output_of_chunk(record: &Map<String, Value>) -> String {
    let text = record["text"].as_str().unwrap();
    text.split_once("\nOutput: ").map(|(_, output)| output.to_string()).unwrap_or_default()
}

fn verdict_fields(record: &Map<String, Value>) -> Map<String, Value> {
    VERDICT_COLUMNS.iter().filter_map(|column| record.get(*column).map(|value| (column.to_string(), value.clone()))).collect()
}

#[test]
fn the_pinned_oracle_source_matches_its_rules_version() {
    let source = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/check_evidence.rs")).unwrap();
    let fingerprint = hex::encode(Sha256::digest(&source));
    assert_eq!(
        (ORACLE_RULES_VERSION, fingerprint.as_str()),
        PINNED_ORACLE,
        "src/check_evidence.rs changed. If any verdict, identity or follow-up judgment can change, raise ORACLE_RULES_VERSION. Then pin the new version and fingerprint here."
    );
}

#[test]
fn every_command_row_carries_a_verdict_and_other_rows_carry_none() {
    let mut archive = archive(&[
        command("long", "completed", run_payload(CARGO_TEST, &cargo_test_run(8, None), json!({"exitCode": 0}))),
        command("plain", "completed", run_payload("git status", "clean", json!({}))),
        command("edit", "completed", json!({"title": "edit", "input": "src/lib.rs", "output": "+fn fixed() {}"})).of_kind("file_change"),
        command("failure", "failed", json!({"title": "boom", "message": "the tool crashed"})).of_kind("error"),
    ]);
    add_message(&archive.source(), "ask", "thread-long", "user", "make the suite green");
    add_message(&archive.source(), "answer", "thread-long", "assistant", "Done. The suite is green.");
    archive.sync();
    let other_kinds: Vec<&Map<String, Value>> = archive.records.iter().filter(|record| record["kind"] != "command_execution").collect();
    let kinds: std::collections::BTreeSet<&str> = other_kinds.iter().map(|record| record["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["assistant_message", "error", "file_change", "user_message"].into_iter().collect());
    for record in other_kinds {
        assert!(verdict_fields(record).is_empty(), "{record:?}");
    }
    let long = &archive.parts("long")[0];
    assert!(output_of_chunk(long).contains("... [+"), "the preview of the long run must be cut");
    assert_eq!(long["oracle_rules"], json!(ORACLE_RULES_VERSION));
    assert_eq!(long["check_verdict"], json!("passed"));
    assert_eq!(long["check_normalized"], json!(CARGO_TEST));
    assert_eq!(long["check_working_dirs"], json!("[\".\"]"));
    assert_eq!(long["follow_up_inert"], json!(0));
    assert_eq!(long["exit_code"], json!(0));
    let plain = &archive.parts("plain")[0];
    assert_eq!(plain["check_verdict"], json!("not_a_check"));
    assert_eq!(plain["follow_up_inert"], json!(1));
    for absent in ["exit_code", "check_normalized", "check_working_dirs"] {
        assert!(!plain.contains_key(absent), "{absent}: {plain:?}");
    }
    let catalog = archive.catalog();
    let count = |sql: &str| -> i64 { catalog.query_row(sql, [], |row| row.get(0)).unwrap() };
    let filled = VERDICT_COLUMNS.iter().map(|column| format!("{column} is not null")).collect::<Vec<_>>().join(" or ");
    assert_eq!(count("select count(*) from memory_chunks where kind != 'command_execution'"), 4);
    assert_eq!(count(&format!("select count(*) from memory_chunks where kind != 'command_execution' and ({filled})")), 0);
    assert_eq!(count("select count(*) from memory_chunks where kind = 'command_execution' and oracle_rules is null"), 0);
}

#[test]
fn the_verdict_holds_no_output_text_and_no_secret() {
    let secret = "sk-ant-api03-1234567890abcdef1234567890";
    let marker = "unique-output-marker-7f3a";
    let archive = archive(&[
        command("secret-env", "completed", run_payload(&format!("ANTHROPIC_API_KEY={secret} cargo test --locked"), marker, json!({"exitCode": 0}))),
        command("secret-out", "completed", run_payload(CARGO_TEST, &format!("{marker} {secret}\n{}", cargo_test_run(8, None)), json!({"exitCode": 0}))),
    ]);
    for item in ["secret-env", "secret-out"] {
        for part in archive.parts(item) {
            let fields = Value::Object(verdict_fields(&part)).to_string();
            assert!(!fields.contains(secret), "{item}: {fields}");
            assert!(!fields.contains("sk-ant"), "{item}: {fields}");
            assert!(!fields.contains(marker), "{item}: {fields}");
        }
    }
    let catalog = Connection::open(archive.root.join("catalog.sqlite")).unwrap();
    let mut statement = catalog.prepare(&format!("select {} from memory_chunks", VERDICT_COLUMNS.join(", "))).unwrap();
    let stored: Vec<String> = statement
        .query_map([], |row| Ok((0..VERDICT_COLUMNS.len()).map(|at| format!("{:?}", row.get_ref(at).unwrap())).collect::<Vec<_>>().join("|")))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(stored.len(), 2);
    for row in stored {
        assert!(!row.contains(secret) && !row.contains(marker), "{row}");
    }
}

fn table_columns(con: &Connection) -> Vec<String> {
    con.prepare("pragma table_info(memory_chunks)").unwrap().query_map([], |row| row.get(1)).unwrap().collect::<Result<_, _>>().unwrap()
}

fn chunk_texts(con: &Connection) -> Vec<String> {
    con.prepare("select text from memory_chunks order by seq").unwrap().query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
}

#[test]
fn thin_prune_keeps_working_on_a_catalog_without_the_verdict_columns_and_its_dry_run_changes_nothing() {
    let archive = archive(&[command("long", "completed", run_payload(CARGO_TEST, &cargo_test_run(8, None), json!({"exitCode": 0})))]);
    let legacy = archive.catalog();
    for column in VERDICT_COLUMNS {
        legacy.execute(&format!("alter table memory_chunks drop column {column}"), []).unwrap();
    }
    let columns = table_columns(&legacy);
    let texts = chunk_texts(&legacy);
    assert!(!texts.is_empty() && texts.iter().all(|text| !text.is_empty()));
    drop(legacy);
    archive.mark_backed_up();
    let dry_run = tabularium::cloud::thin_prune_local_data(&archive.root, false, true).unwrap();
    assert_eq!(dry_run["catalog"]["pruned_chunks"], json!(texts.len()), "{dry_run}");
    assert_eq!(table_columns(&archive.catalog()), columns);
    assert_eq!(chunk_texts(&archive.catalog()), texts);
    let pruned = tabularium::cloud::thin_prune_local_data(&archive.root, false, false).unwrap();
    assert_eq!(pruned["catalog"]["pruned_chunks"], json!(texts.len()), "{pruned}");
    assert_eq!(table_columns(&archive.catalog()), columns);
    assert!(chunk_texts(&archive.catalog()).iter().all(String::is_empty));
}

#[test]
fn a_real_thin_prune_clears_the_text_and_keeps_the_stored_verdicts() {
    let archive = archive(&[
        command("long", "completed", run_payload(CARGO_TEST, &cargo_test_run(8, None), json!({"exitCode": 0}))),
        command("plain", "completed", run_payload("git status", "clean", json!({"exitCode": 0}))),
    ]);
    let verdicts = |con: &Connection| -> Vec<StoredVerdict> {
        let mut statement = con.prepare(&format!("select {} from memory_chunks order by seq", VERDICT_COLUMNS.join(", "))).unwrap();
        let rows = statement.query_map([], |row| StoredVerdict::from_row(row, 0)).unwrap().collect::<Result<_, _>>().unwrap();
        rows
    };
    let before = verdicts(&archive.catalog());
    assert!(before.len() >= 2 && before.iter().all(|verdict| verdict.oracle_rules == Some(ORACLE_RULES_VERSION)), "{before:?}");
    archive.mark_backed_up();
    let pruned = tabularium::cloud::thin_prune_local_data(&archive.root, false, false).unwrap();
    assert_eq!(pruned["catalog"]["pruned_chunks"], json!(before.len()), "{pruned}");
    assert!(chunk_texts(&archive.catalog()).iter().all(String::is_empty));
    assert_eq!(verdicts(&archive.catalog()), before);
}

const UPGRADE_THREAD: &str = "thread-upgrade";
const UPGRADE_CLAIM: &str = "Done. Verified: the upgrade case is finished and documented.";

struct Upgrade {
    archive: Archive,
    pre_branch_records: Vec<Map<String, Value>>,
    seqs_before: Vec<(String, i64)>,
}

fn upgrade_after_the_source_touches_an_old_check() -> Upgrade {
    let mut archive = archive(&[
        command("check", "completed", run_payload(CARGO_TEST, &cargo_test_run(8, None), json!({"exitCode": 0}))).in_thread(UPGRADE_THREAD),
        command("edit", "completed", json!({"title": "edit", "input": "src/lib.rs", "output": "+fn fixed() {}"})).of_kind("file_change").in_thread(UPGRADE_THREAD),
    ]);
    add_message(&archive.source(), "claim", UPGRADE_THREAD, "assistant", UPGRADE_CLAIM);
    archive.sync();
    let seq_of = |records: &[Map<String, Value>], item: &str| records.iter().find(|record| record["item_id"] == item).unwrap()["seq"].as_i64().unwrap();
    assert!(seq_of(&archive.records, "check") < seq_of(&archive.records, "edit"));
    assert!(seq_of(&archive.records, "edit") < seq_of(&archive.records, "claim"));
    let cleared = VERDICT_COLUMNS.iter().map(|column| format!("{column} = null")).collect::<Vec<_>>().join(", ");
    archive.catalog().execute(&format!("update memory_chunks set {cleared}"), []).unwrap();
    let pre_branch_records: Vec<Map<String, Value>> = archive
        .records
        .iter()
        .map(|record| record.iter().filter(|(key, _)| !VERDICT_COLUMNS.contains(&key.as_str())).map(|(key, value)| (key.clone(), value.clone())).collect())
        .collect();
    let seqs_before = archive.catalog_seqs();
    archive.source().execute("update orchestration_v2_projection_turn_items set updated_at = '2026-12-02T00:00:00Z' where turn_item_id = 'check'", []).unwrap();
    archive.sync();
    Upgrade { archive, pre_branch_records, seqs_before }
}

#[test]
fn a_verdict_only_change_updates_the_catalog_row_in_place_and_exports_nothing() {
    let upgrade = upgrade_after_the_source_touches_an_old_check();
    assert_eq!(upgrade.archive.catalog_seqs(), upgrade.seqs_before);
    let exported_seqs = |records: &[Map<String, Value>]| records.iter().map(|record| record["seq"].as_i64().unwrap()).collect::<Vec<_>>();
    assert_eq!(exported_seqs(&upgrade.archive.records), exported_seqs(&upgrade.pre_branch_records));
    let stored: (Option<i64>, Option<String>) = upgrade
        .archive
        .catalog()
        .query_row("select oracle_rules, check_verdict from memory_chunks where item_id = 'check'", [], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    assert_eq!(stored, (Some(ORACLE_RULES_VERSION), Some("passed".to_string())));
}

fn passing_verdict() -> StoredVerdict {
    StoredVerdict {
        oracle_rules: Some(ORACLE_RULES_VERSION),
        check_verdict: Some("passed".to_string()),
        check_normalized: Some(CARGO_TEST.to_string()),
        check_working_dirs: Some("[\".\"]".to_string()),
        follow_up_inert: Some(0),
        exit_code: Some(0),
    }
}

fn inert_verdict() -> StoredVerdict {
    StoredVerdict {
        oracle_rules: Some(ORACLE_RULES_VERSION),
        check_verdict: Some("not_a_check".to_string()),
        check_normalized: None,
        check_working_dirs: None,
        follow_up_inert: Some(1),
        exit_code: Some(0),
    }
}

#[test]
fn a_stored_verdict_that_contradicts_its_own_run_never_passes_and_is_never_inert() {
    assert!(passing_verdict().current_judgment("completed").is_some());
    assert!(StoredVerdict { exit_code: None, ..passing_verdict() }.current_judgment("completed").is_some());
    assert!(inert_verdict().current_judgment("completed").is_some());
    assert!(StoredVerdict { exit_code: None, ..inert_verdict() }.current_judgment("completed").is_some());
    let contradicting: Vec<(&str, StoredVerdict, &str)> = vec![
        ("a pass with status failed", passing_verdict(), "failed"),
        ("a pass with status cancelled", passing_verdict(), "cancelled"),
        ("a pass with an empty status", passing_verdict(), ""),
        ("a pass with exit 1", StoredVerdict { exit_code: Some(1), ..passing_verdict() }, "completed"),
        ("a pass with exit -11", StoredVerdict { exit_code: Some(-11), ..passing_verdict() }, "completed"),
        ("a pass with an empty check", StoredVerdict { check_normalized: Some(String::new()), ..passing_verdict() }, "completed"),
        ("a pass with no working dir", StoredVerdict { check_working_dirs: Some("[]".to_string()), ..passing_verdict() }, "completed"),
        ("a pass with an empty working dir", StoredVerdict { check_working_dirs: Some("[\"\"]".to_string()), ..passing_verdict() }, "completed"),
        ("an inert follow-up with status failed", inert_verdict(), "failed"),
        ("an inert follow-up with an empty status", inert_verdict(), ""),
        ("an inert follow-up with exit 1", StoredVerdict { exit_code: Some(1), ..inert_verdict() }, "completed"),
        ("a pass that is also inert", StoredVerdict { follow_up_inert: Some(1), ..passing_verdict() }, "completed"),
        ("a pass with a blank check and dir", StoredVerdict { check_normalized: Some("   ".to_string()), check_working_dirs: Some("[\"   \"]".to_string()), ..passing_verdict() }, "completed"),
        ("a failure that is inert", StoredVerdict { check_verdict: Some("failed".to_string()), follow_up_inert: Some(1), ..passing_verdict() }, "completed"),
        ("a redacted run that is inert", StoredVerdict { check_verdict: Some("unproven:redacted".to_string()), follow_up_inert: Some(1), ..passing_verdict() }, "completed"),
        ("a truncated run that is inert", StoredVerdict { check_verdict: Some("unproven:truncated".to_string()), follow_up_inert: Some(1), ..passing_verdict() }, "completed"),
        ("an unfinished status on a completed run", StoredVerdict { check_verdict: Some("unproven:status_not_completed".to_string()), ..passing_verdict() }, "completed"),
        ("a failure without its check", StoredVerdict { check_verdict: Some("failed".to_string()), check_normalized: None, check_working_dirs: None, ..passing_verdict() }, "completed"),
        ("a non-check that names a check", StoredVerdict { check_verdict: Some("not_a_check".to_string()), ..passing_verdict() }, "completed"),
    ];
    for (name, verdict, status) in contradicting {
        let judgment = verdict.current_judgment(status).unwrap_or_else(|| panic!("{name}: a contradiction must fail closed, not fall back to the text oracle"));
        assert!(!judgment.inert_follow_up, "{name}");
        let known_failure = status == "failed" || verdict.exit_code.is_some_and(|code| code != 0) || verdict.check_verdict.as_deref() == Some("failed");
        if known_failure {
            assert_eq!(judgment.check, CheckRun::Failed, "{name}: a contradiction must not hide a known failure");
        } else {
            assert!(matches!(judgment.check, CheckRun::Unproven(_)), "{name}: {judgment:?}");
        }
    }
    let malformed: Vec<(&str, StoredVerdict)> = vec![
        ("a missing follow-up flag with exit 1", StoredVerdict { follow_up_inert: None, exit_code: Some(1), ..passing_verdict() }),
        ("an out-of-range follow-up flag with exit 1", StoredVerdict { follow_up_inert: Some(2), exit_code: Some(1), ..passing_verdict() }),
        ("working dirs that are not JSON with exit 1", StoredVerdict { check_working_dirs: Some("not-json".to_string()), exit_code: Some(1), ..passing_verdict() }),
        ("an unknown unproven reason with exit 1", StoredVerdict { check_verdict: Some("unproven:future".to_string()), exit_code: Some(1), ..passing_verdict() }),
        ("a missing verdict with exit 1", StoredVerdict { check_verdict: None, exit_code: Some(1), ..passing_verdict() }),
        ("a missing summary on a failed run", StoredVerdict { check_verdict: Some("unproven:missing_summary".to_string()), exit_code: Some(1), ..passing_verdict() }),
        ("a redaction on a failed run", StoredVerdict { check_verdict: Some("unproven:redacted".to_string()), exit_code: Some(1), ..passing_verdict() }),
    ];
    for (name, verdict) in malformed {
        let status = if name.ends_with("on a failed run") { "failed" } else { "completed" };
        let judgment = verdict.current_judgment(status).unwrap_or_else(|| panic!("{name}: a current-rules row must never fall back"));
        assert_eq!(judgment.check, CheckRun::Failed, "{name}");
        assert!(!judgment.inert_follow_up, "{name}");
    }
    let blank_dir = StoredVerdict { check_working_dirs: Some("[\"   \"]".to_string()), ..passing_verdict() };
    assert!(!matches!(blank_dir.current_judgment("completed").unwrap().check, CheckRun::Passed { .. }));
}

fn verdict_record(verdict: &StoredVerdict) -> Map<String, Value> {
    let mut record = Map::new();
    verdict.insert_into_json(&mut record);
    record
}

#[test]
fn a_stored_verdict_with_any_wrong_typed_field_is_rejected_whole() {
    for verdict in [passing_verdict(), inert_verdict()] {
        assert_eq!(StoredVerdict::from_json(&verdict_record(&verdict)), verdict);
    }
    let wrong_types = [
        ("exit_code", json!("0")),
        ("exit_code", json!(0.5)),
        ("exit_code", json!(false)),
        ("exit_code", json!(null)),
        ("check_normalized", json!(7)),
        ("check_working_dirs", json!(["."])),
        ("follow_up_inert", json!(false)),
        ("oracle_rules", json!("1")),
        ("check_verdict", json!(null)),
    ];
    for (field, value) in wrong_types {
        for verdict in [passing_verdict(), inert_verdict()] {
            let mut record = verdict_record(&verdict);
            record.insert(field.to_string(), value.clone());
            assert_eq!(StoredVerdict::from_json(&record), StoredVerdict::NONE, "{field} = {value}");
        }
    }
    let con = Connection::open_in_memory().unwrap();
    let read_row = |values: &str| -> StoredVerdict { con.query_row(&format!("select {values}"), [], |row| StoredVerdict::from_row(row, 0)).unwrap() };
    let rules = ORACLE_RULES_VERSION;
    assert_eq!(read_row(&format!("{rules}, 'passed', 'cargo test --locked', '[\".\"]', 0, 0")), passing_verdict());
    for values in [
        format!("{rules}, 'passed', 'cargo test --locked', '[\".\"]', 0, '0'"),
        format!("{rules}, 'passed', 'cargo test --locked', '[\".\"]', 0, 0.0"),
        format!("{rules}, 'passed', 7, '[\".\"]', 0, 0"),
        format!("{rules}, 'passed', 'cargo test --locked', x'5b222e225d', 0, 0"),
        format!("{rules}, 'not_a_check', null, null, '1', 0"),
        format!("'{rules}', 'passed', 'cargo test --locked', '[\".\"]', 0, 0"),
    ] {
        assert_eq!(read_row(&values), StoredVerdict::NONE, "{values}");
    }
}

#[cfg(feature = "server")]
mod consumers {
    use super::*;
    use std::sync::Arc;
    use tabularium::server::config::Settings;
    use tabularium::server::intelligence;
    use tabularium::server::resume::{self, ResumeRequest};
    use tabularium::server::store::MemoryStore;

    const CLIPPY_DENYING_WARNINGS: &str = "cargo clippy --locked --all-targets -- -D warnings";

    fn cargo_run_with_middle(middle: &str) -> String {
        format!("{}{middle}{}", cargo_test_run(4, None), cargo_test_run(4, None))
    }

    fn clippy_run_with_middle(middle: &str) -> String {
        let head = "    Checking dep v1.0.0\n".repeat(60);
        let body = "    Checking dep v1.0.0\n".repeat(150);
        format!("{head}{middle}{body}    Finished `dev` profile [unoptimized + debuginfo] target(s) in 4.2s\n")
    }

    fn go_verbose_run_with_middle(middle: &str) -> String {
        let passing = |from: usize| (from..from + 40).map(|n| format!("=== RUN   TestCase{n}\n--- PASS: TestCase{n} (0.00s)\n")).collect::<String>();
        format!("{}{middle}{}PASS\nok  \texample.com/svc\t0.412s\n", passing(0), passing(40))
    }

    fn pytest_run_with_middle(middle: &str) -> String {
        let dots = "tests/test_x.py ..........\n".repeat(60);
        format!("{dots}{middle}{dots}===== 1200 passed in 8.31s =====\n")
    }

    fn ruff_run_with_middle(middle: &str) -> String {
        let noise = "src/a.py: ok\n".repeat(200);
        format!("{noise}{middle}{noise}All checks passed!\n")
    }

    fn long_title() -> String {
        format!("Run the full suite {}", "and keep going ".repeat(130))
    }

    struct Server {
        _tmp: tempfile::TempDir,
        store: Arc<MemoryStore>,
    }

    fn server() -> Server {
        let tmp = tempfile::tempdir().unwrap();
        let mut settings = Settings::from_env();
        settings.data_dir = tmp.path().join("server");
        settings.chunks_dir_override = Some(tmp.path().join("chunks"));
        settings.vector_dim = 16;
        settings.rclone_remote = String::new();
        let store = Arc::new(MemoryStore::open(&settings.db_path(), &settings.index_path(), 16, settings.concurrent_searches()).unwrap());
        Server { _tmp: tmp, store }
    }

    impl Server {
        fn load(&self, rows: &[Map<String, Value>]) {
            let vectors = vec![vec![0.25f32; 16]; rows.len()];
            self.store.upsert_batch(rows, &vectors).unwrap();
            intelligence::refresh_intelligence(&self.store).unwrap();
        }
    }

    fn placed(mut record: Map<String, Value>, seq: i64, thread: &str, minute: u32) -> Map<String, Value> {
        let chunk_id = format!("{thread}/{}", record["chunk_id"].as_str().unwrap());
        record.insert("chunk_id".into(), json!(chunk_id));
        record.insert("seq".into(), json!(seq));
        record.insert("thread_id".into(), json!(thread));
        record.insert("created_at".into(), json!(format!("2026-12-01T10:{minute:02}:00Z")));
        record
    }

    fn message(seq: i64, kind: &str, thread: &str, minute: u32, text: &str) -> Map<String, Value> {
        json!({
            "seq": seq, "chunk_id": format!("{kind}:{seq}"), "content_sha256": format!("sha{seq}"), "kind": kind,
            "thread_id": thread, "project_title": PROJECT, "workspace_root": WORKSPACE, "status": "", "file_paths": [],
            "created_at": format!("2026-12-01T10:{minute:02}:00Z"), "text": text,
        })
        .as_object()
        .unwrap()
        .clone()
    }

    fn without_verdict(parts: Vec<Map<String, Value>>) -> Vec<Map<String, Value>> {
        parts
            .into_iter()
            .map(|mut part| {
                for column in VERDICT_COLUMNS {
                    part.remove(column);
                }
                part
            })
            .collect()
    }

    fn with_fields(parts: Vec<Map<String, Value>>, fields: Value) -> Vec<Map<String, Value>> {
        parts
            .into_iter()
            .map(|mut part| {
                part.extend(fields.as_object().unwrap().clone());
                part
            })
            .collect()
    }

    struct ResumeCase {
        name: String,
        entities: Vec<Vec<Map<String, Value>>>,
        expected: &'static str,
    }

    fn resume_case(name: &str, entities: Vec<Vec<Map<String, Value>>>, expected: &'static str) -> ResumeCase {
        ResumeCase { name: name.to_string(), entities, expected }
    }

    fn assert_resume_evidence(cases: Vec<ResumeCase>) {
        let server = server();
        let mut rows = Vec::new();
        for (index, case) in cases.iter().enumerate() {
            let thread = format!("resume-case-{index}");
            let mut seq = 10_000 + index as i64 * 100;
            rows.push(message(seq, "assistant_message", &thread, 0, &format!("Done. Verified: case {index} is finished and documented.")));
            for entity in &case.entities {
                for part in entity {
                    seq += 1;
                    rows.push(placed(part.clone(), seq, &thread, 1));
                }
            }
        }
        server.load(&rows);
        let request = ResumeRequest {
            project: PROJECT.to_string(),
            since_seq: None,
            thread_id: String::new(),
            limit: 50,
            max_bytes: 32_000,
            scan_limit: resume::MAX_SCANNED_ROWS,
        };
        let resume = resume::build_resume(&server.store, &request).unwrap();
        for (index, case) in cases.iter().enumerate() {
            let needle = format!("case {index} is finished");
            let item = resume["completed"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["text"].as_str().is_some_and(|text| text.contains(&needle)))
                .unwrap_or_else(|| panic!("{}: no completed item in {resume}", case.name));
            assert_eq!(item["evidence"], json!(case.expected), "{}", case.name);
        }
    }

    fn failing_cargo_output(word: &str) -> String {
        format!("error[E0599]: no method named `frobnicate_{word}` found\ntest result: FAILED")
    }

    fn distilled_resolution(failing: Vec<Map<String, Value>>, passing: Vec<Map<String, Value>>) -> String {
        let server = server();
        let thread = "distill-thread";
        let mut rows = vec![message(1, "user_message", thread, 0, "make the test suite green again")];
        let mut seq = 1;
        for part in failing {
            seq += 1;
            rows.push(placed(part, seq, thread, 1));
        }
        let mut edit = message(50, "file_change", thread, 2, "[file_change] (completed)\nFile: src/lib.rs\nInput: src/lib.rs\nOutput: --- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n+fn frobnicate() {}");
        edit.insert("status".into(), json!("completed"));
        edit.insert("file_paths".into(), json!(["src/lib.rs"]));
        rows.push(edit);
        rows.push(message(51, "assistant_message", thread, 3, "The failure comes from the missing frobnicate method, so I will add it to src/lib.rs and run the suite again."));
        let mut seq = 60;
        for part in passing {
            seq += 1;
            rows.push(placed(part, seq, thread, 4));
        }
        server.load(&rows);
        let fixes = intelligence::search_error_fixes(&server.store, "frobnicate", 10, "").unwrap();
        let fix = fixes.into_iter().find(|fix| fix["thread_id"] == thread).expect("an error fix pair");
        fix["resolution"].as_str().unwrap().to_string()
    }

    #[test]
    fn a_long_passing_cargo_test_with_exit_code_zero_is_verified_by_resume_and_by_distillation() {
        let archive = archive(&[
            command("long-pass", "completed", run_payload(CARGO_TEST, &cargo_test_run(8, None), json!({"exitCode": 0}))),
            command("fail", "failed", run_payload(CARGO_TEST, &failing_cargo_output("alpha"), json!({"exitCode": 101}))),
        ]);
        let long_pass = archive.parts("long-pass");
        assert!(output_of_chunk(&long_pass[0]).contains("... [+"), "the preview must be cut");
        assert_resume_evidence(vec![
            resume_case("long passing run", vec![long_pass.clone()], "verified_by_check"),
            resume_case("the same run as an old row", vec![without_verdict(long_pass.clone())], "agent_reported"),
        ]);
        assert_eq!(distilled_resolution(archive.parts("fail"), long_pass.clone()), "verified");
        assert_eq!(distilled_resolution(archive.parts("fail"), without_verdict(long_pass)), "attempted");
    }

    #[test]
    fn a_split_passing_check_verifies_in_resume_and_an_old_split_row_does_not() {
        let mut long_title_payload = run_payload(CARGO_TEST, &cargo_test_run(8, None), json!({"exitCode": 0}));
        long_title_payload["title"] = json!(long_title());
        let long_mypy_command = format!("mypy {}", (0..55).map(|n| format!("src/pkg_a/mod_{n:02}.py")).collect::<Vec<_>>().join(" "));
        let archive = archive(&[
            command("titled", "completed", long_title_payload),
            command("long-input", "completed", run_payload(&long_mypy_command, &format!("{}Success: no issues found in 55 source files\n", "note: checked module\n".repeat(45)), json!({"exitCode": 0}))),
        ]);
        let titled = archive.parts("titled");
        let long_input = archive.parts("long-input");
        assert!(titled.len() > 1 && long_input.len() > 1, "both runs must be split");
        assert!(!titled[0]["text"].as_str().unwrap().contains("\nInput: "), "part #0 must end inside the title");
        assert_resume_evidence(vec![
            resume_case("split by a long title", vec![titled.clone()], "verified_by_check"),
            resume_case("split by a long command", vec![long_input.clone()], "verified_by_check"),
            resume_case("split by a long title, old row", vec![without_verdict(titled)], "agent_reported"),
            resume_case("split by a long command, old row", vec![without_verdict(long_input)], "agent_reported"),
        ]);
    }

    #[test]
    fn a_problem_only_in_the_middle_of_a_long_output_is_never_verified() {
        let middles: Vec<(&str, &str, &str, String)> = vec![
            ("ascii charset escape hiding a failed test", CARGO_TEST, "hidden", cargo_run_with_middle("\x1b(Btest suite_9::hidden ... FAILED\n")),
            ("8-bit CSI hiding a failed test", CARGO_TEST, "hidden", cargo_run_with_middle("\u{9b}31mtest suite_9::hidden ... FAILED\n")),
            ("8-bit CSI alone", CARGO_TEST, "\u{9b}", cargo_run_with_middle("\u{9b}0m\n")),
            ("unclosed running header", CARGO_TEST, "running 3 tests", cargo_run_with_middle("running 3 tests\ntest stray ... ok\n")),
            (
                "filtered out tests",
                CARGO_TEST,
                "3 filtered out",
                cargo_run_with_middle("running 12 tests\ntest result: ok. 9 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.01s\n"),
            ),
            ("an unread exit status mention", CARGO_TEST, "exited with status", cargo_run_with_middle("child process exited with status\n")),
            ("a nonzero exit mention", CARGO_TEST, "exited with code 2", cargo_run_with_middle("helper exited with code 2\n")),
            ("a harness truncation marker", CARGO_TEST, "500 more lines", cargo_run_with_middle("... 500 more lines\n")),
            ("a failed result", CARGO_TEST, "FAILED", cargo_test_run(8, Some(3))),
            ("a panic", CARGO_TEST, "panicked", cargo_run_with_middle("thread 'main' panicked at src/lib.rs:9:5:\n")),
            ("a denied clippy warning", CLIPPY_DENYING_WARNINGS, "warning:", clippy_run_with_middle("warning: unused variable `x`\n")),
            ("a denied clippy warning behind an escape", CLIPPY_DENYING_WARNINGS, "warning:", clippy_run_with_middle("\x1b(Bwarning: unused variable `x`\n")),
            ("a go test skip", "go test -v ./...", "SKIP", go_verbose_run_with_middle("--- SKIP: TestSkipped (0.00s)\n")),
            ("a pytest error", "pytest -q", "ERROR", pytest_run_with_middle("ERROR tests/test_y.py::test_setup - RuntimeError\n")),
            ("an empty scope notice", "ruff check .", "no python files", ruff_run_with_middle("warning: no python files found\n")),
        ];
        let mut commands = Vec::new();
        for (index, (_, check, _, output)) in middles.iter().enumerate() {
            commands.push(command(&format!("middle-{index}"), "completed", run_payload(check, output, json!({"exitCode": 0}))));
        }
        let controls = [
            (CARGO_TEST, cargo_run_with_middle("")),
            (CLIPPY_DENYING_WARNINGS, clippy_run_with_middle("")),
            ("go test -v ./...", go_verbose_run_with_middle("")),
            ("pytest -q", pytest_run_with_middle("")),
            ("ruff check .", ruff_run_with_middle("")),
        ];
        for (index, (check, output)) in controls.iter().enumerate() {
            commands.push(command(&format!("control-{index}"), "completed", run_payload(check, output, json!({"exitCode": 0}))));
        }
        let archive = archive(&commands);
        let mut cases = Vec::new();
        for (index, (name, _, problem, _)) in middles.iter().enumerate() {
            let parts = archive.parts(&format!("middle-{index}"));
            let preview = output_of_chunk(&parts[0]);
            assert!(preview.contains("... [+"), "{name}: the preview must be cut");
            assert!(!preview.contains(problem), "{name}: the problem must stay out of the preview");
            assert_ne!(parts[0]["check_verdict"], json!("passed"), "{name}");
            cases.push(resume_case(name, vec![parts], "agent_reported"));
        }
        for (index, (check, _)) in controls.iter().enumerate() {
            cases.push(resume_case(&format!("clean {check}"), vec![archive.parts(&format!("control-{index}"))], "verified_by_check"));
        }
        assert_resume_evidence(cases);
    }

    #[test]
    fn exit_codes_that_fail_disagree_or_cannot_be_read_are_never_verified() {
        let passing = cargo_test_run(8, None);
        let header = |code: i64| format!("Command exited with code {code}.\n\nCommand output:\n{}", cargo_test_run(1, None));
        let cases: Vec<(&str, String, Value)> = vec![
            ("exit 101", passing.clone(), json!({"exitCode": 101})),
            ("exit -11", passing.clone(), json!({"exitCode": -11})),
            ("conflicting keys", passing.clone(), json!({"exitCode": 0, "item": {"exit_code": 1}})),
            ("a string exit code", passing.clone(), json!({"exitCode": "0"})),
            ("a boolean exit code", passing.clone(), json!({"exitCode": false})),
            ("a nonzero header against a zero payload", header(1), json!({"exitCode": 0})),
            ("a zero header against a nonzero payload", header(0), json!({"exitCode": 1})),
        ];
        let commands: Vec<Command> =
            cases.iter().enumerate().map(|(index, (_, output, extra))| command(&format!("exit-{index}"), "completed", run_payload(CARGO_TEST, output, extra.clone()))).collect();
        let archive = archive(&commands);
        let resume_cases = cases
            .iter()
            .enumerate()
            .map(|(index, (name, _, _))| resume_case(name, vec![archive.parts(&format!("exit-{index}"))], "agent_reported"))
            .collect();
        assert_resume_evidence(resume_cases);
    }

    #[test]
    fn a_split_chunk_cut_inside_its_input_never_verifies_a_hidden_shape_or_a_failing_header() {
        let titled = |input: &str, output: &str, extra: Value| {
            let mut payload = run_payload(input, output, extra);
            payload["title"] = json!(long_title());
            payload
        };
        let failing_header = format!("Command exited with code 1.\n\nCommand output:\n{}", cargo_test_run(1, None));
        let archive = archive(&[
            command("or-true", "completed", titled("cargo test --locked || true", &cargo_test_run(8, None), json!({"exitCode": 0}))),
            command("header", "completed", titled(CARGO_TEST, &failing_header, json!({"exitCode": 0}))),
            command("header-agrees", "completed", titled(CARGO_TEST, &failing_header, json!({"exitCode": 1}))),
        ]);
        let mut cases = Vec::new();
        for item in ["or-true", "header", "header-agrees"] {
            let parts = archive.parts(item);
            assert!(parts.len() > 1, "{item} must be split");
            assert!(!parts[0]["text"].as_str().unwrap().contains("\nInput: "), "{item}: part #0 must end inside the title");
            cases.push(resume_case(item, vec![parts], "agent_reported"));
        }
        assert_resume_evidence(cases);
        assert_ne!(archive.parts("or-true")[0]["check_verdict"], json!("passed"));
        assert_eq!(archive.parts("header-agrees")[0]["check_verdict"], json!("failed"));
    }

    #[test]
    fn a_follow_up_that_failed_anywhere_in_its_output_breaks_the_verified_claim() {
        let panicking_log = format!("{}thread 'main' panicked at src/main.rs:3:1\n{}", "log line\n".repeat(200), "log line\n".repeat(200));
        let archive = archive(&[
            command("pass", "completed", run_payload(CARGO_TEST, &cargo_test_run(1, None), json!({"exitCode": 0}))),
            command("cat-panic", "completed", run_payload("cat build.log", &panicking_log, json!({"exitCode": 0}))),
            command("status-one", "completed", run_payload("git status", "On branch main", json!({"exitCode": 1}))),
            command("status-clash", "completed", run_payload("git status", "On branch main", json!({"exitCode": 0, "item": {"exitCode": 2}}))),
            command("status-zero", "completed", run_payload("git status", "On branch main", json!({"exitCode": 0}))),
            command("cat-clean", "completed", run_payload("cat build.log", &"log line\n".repeat(400), json!({"exitCode": 0}))),
        ]);
        let pass = archive.parts("pass");
        assert!(output_of_chunk(&archive.parts("cat-panic")[0]).contains("... [+"));
        assert!(!output_of_chunk(&archive.parts("cat-panic")[0]).contains("panicked"));
        assert_resume_evidence(vec![
            resume_case("a panic in the middle of a follow-up", vec![pass.clone(), archive.parts("cat-panic")], "agent_reported"),
            resume_case("a follow-up with exit 1", vec![pass.clone(), archive.parts("status-one")], "agent_reported"),
            resume_case("a follow-up with conflicting exit keys", vec![pass.clone(), archive.parts("status-clash")], "agent_reported"),
            resume_case("a follow-up with exit 0", vec![pass.clone(), archive.parts("status-zero")], "verified_by_check"),
            resume_case("a long clean follow-up", vec![pass, archive.parts("cat-clean")], "verified_by_check"),
        ]);
    }

    #[test]
    fn a_verdict_from_other_rules_or_with_malformed_fields_is_ignored() {
        let archive = archive(&[
            command("long-pass", "completed", run_payload(CARGO_TEST, &cargo_test_run(8, None), json!({"exitCode": 0}))),
            command("short-pass", "completed", run_payload(CARGO_TEST, &cargo_test_run(1, None), json!({"exitCode": 0}))),
        ]);
        let long_pass = archive.parts("long-pass");
        assert_resume_evidence(vec![
            resume_case("current rules", vec![long_pass.clone()], "verified_by_check"),
            resume_case("older rules", vec![with_fields(long_pass.clone(), json!({"oracle_rules": ORACLE_RULES_VERSION - 1}))], "agent_reported"),
            resume_case("newer rules", vec![with_fields(long_pass.clone(), json!({"oracle_rules": ORACLE_RULES_VERSION + 1}))], "agent_reported"),
            resume_case("a boolean rules version", vec![with_fields(long_pass.clone(), json!({"oracle_rules": true}))], "agent_reported"),
            resume_case("a boolean follow-up flag", vec![with_fields(long_pass.clone(), json!({"follow_up_inert": false}))], "agent_reported"),
            resume_case("an unknown verdict", vec![with_fields(long_pass.clone(), json!({"check_verdict": "probably_passed"}))], "agent_reported"),
            resume_case("a pass without its working dirs", vec![without_fields(long_pass.clone(), "check_working_dirs")], "agent_reported"),
            resume_case("working dirs that are not a list", vec![with_fields(long_pass.clone(), json!({"check_working_dirs": "."}))], "agent_reported"),
            resume_case("a string exit code", vec![with_fields(long_pass.clone(), json!({"exit_code": "1"}))], "agent_reported"),
            resume_case("a pass on a failed row", vec![with_fields(long_pass.clone(), json!({"status": "failed"}))], "agent_reported"),
            resume_case("a pass with exit 1", vec![with_fields(long_pass.clone(), json!({"exit_code": 1}))], "agent_reported"),
            resume_case("a pass with an empty check", vec![with_fields(long_pass.clone(), json!({"check_normalized": ""}))], "agent_reported"),
            resume_case("a pass with no working dir", vec![with_fields(long_pass, json!({"check_working_dirs": "[]"}))], "agent_reported"),
            resume_case("a short run as an old row", vec![without_verdict(archive.parts("short-pass"))], "verified_by_check"),
        ]);
    }

    const PEM_HEADER: &str = "-----BEGIN RSA PRIVATE KEY-----\n";
    const PEM_FOOTER: &str = "-----END RSA PRIVATE KEY-----\n";
    const FINISHED: &str = "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 4.2s\n";

    #[test]
    fn a_redaction_that_could_hide_failure_evidence_never_verifies_a_check() {
        let wrapped_warning = format!("{PEM_HEADER}warning: unused variable `x`\n{PEM_FOOTER}");
        let long_cases: Vec<(&str, &str, String)> = vec![
            ("a key block around a denied clippy warning", CLIPPY_DENYING_WARNINGS, clippy_run_with_middle(&wrapped_warning)),
            ("an unclosed key before a ruff error", "ruff check .", ruff_run_with_middle(&format!("{PEM_HEADER}src/b.py:1:1: error: F401 unused import\n"))),
            ("an unclosed key before a zero-files notice", "ruff check .", ruff_run_with_middle(&format!("{PEM_HEADER}warning: no python files found\n"))),
            ("an unclosed key before a truncation marker", "ruff check .", ruff_run_with_middle(&format!("{PEM_HEADER}... 500 more lines\n"))),
        ];
        let short_cases: Vec<(&str, &str, String)> = vec![
            ("a short clippy run with a key block around a warning", CLIPPY_DENYING_WARNINGS, format!("    Checking dep v1.0.0\n{wrapped_warning}{FINISHED}")),
            (
                "a short ruff run with an unclosed key before an error",
                "ruff check .",
                format!("Command exited with code 0.\n\nCommand output:\n{PEM_HEADER}src/b.py:1:1: error: F401 unused import\n"),
            ),
        ];
        let mut commands = Vec::new();
        for (index, (_, check, output)) in long_cases.iter().chain(&short_cases).enumerate() {
            commands.push(command(&format!("hidden-{index}"), "completed", run_payload(check, output, json!({"exitCode": 0}))));
        }
        commands.push(command("control-long", "completed", run_payload(CLIPPY_DENYING_WARNINGS, &clippy_run_with_middle(""), json!({"exitCode": 0}))));
        commands.push(command("control-short", "completed", run_payload(CLIPPY_DENYING_WARNINGS, &format!("    Checking dep v1.0.0\n{FINISHED}"), json!({"exitCode": 0}))));
        let archive = archive(&commands);
        let mut cases = Vec::new();
        for (index, (name, _, _)) in long_cases.iter().chain(&short_cases).enumerate() {
            let parts = archive.parts(&format!("hidden-{index}"));
            let preview_shows_the_marker = parts[0]["text"].as_str().unwrap().contains("[REDACTED:PRIVATE_KEY]");
            assert_eq!(preview_shows_the_marker, index >= long_cases.len(), "{name}");
            assert_eq!(parts[0]["check_verdict"], json!("unproven:redacted"), "{name}");
            cases.push(resume_case(name, vec![parts.clone()], "agent_reported"));
            cases.push(resume_case(&format!("{name}, old row"), vec![without_verdict(parts)], "agent_reported"));
        }
        cases.push(resume_case("a clean long clippy run", vec![archive.parts("control-long")], "verified_by_check"));
        cases.push(resume_case("a clean short clippy run", vec![archive.parts("control-short")], "verified_by_check"));
        cases.push(resume_case("a clean short clippy run, old row", vec![without_verdict(archive.parts("control-short"))], "verified_by_check"));
        assert_resume_evidence(cases);
    }

    #[test]
    fn a_follow_up_with_redacted_text_or_an_unstripped_escape_breaks_the_verified_claim() {
        let archive = archive(&[
            command("pass", "completed", run_payload(CARGO_TEST, &cargo_test_run(1, None), json!({"exitCode": 0}))),
            command(
                "hook-panic",
                "completed",
                run_payload("git commit -m fix", &format!("[main 1a2b3c4] fix\n{PEM_HEADER}thread 'main' panicked at hooks/pre_commit.rs:3:1\n"), json!({"exitCode": 0})),
            ),
            command("flag-swallow", "completed", run_payload("git status --token=abcdef123&&rm -rf src", "On branch main", json!({"exitCode": 0}))),
            command("assignment-swallow", "completed", run_payload("echo TOKEN=abcdef123&&rm -rf src", "TOKEN=abcdef123", json!({"exitCode": 0}))),
            command("escaped-exit", "completed", run_payload("cat build.log", "build step\n\x1b(Bexited with code 1\n", json!({"exitCode": 0}))),
            command("escaped-panic", "completed", run_payload("cat build.log", "build step\n\x1b(Bpanicked at src/main.rs:3:1\n", json!({"exitCode": 0}))),
            command("clean", "completed", run_payload("git commit -m fix", "[main 1a2b3c4] fix\n", json!({"exitCode": 0}))),
        ]);
        let pass = archive.parts("pass");
        let mut cases = Vec::new();
        for item in ["hook-panic", "flag-swallow", "assignment-swallow", "escaped-exit", "escaped-panic"] {
            let follow_up = archive.parts(item);
            assert_eq!(follow_up[0]["follow_up_inert"], json!(0), "{item}");
            cases.push(resume_case(item, vec![pass.clone(), follow_up.clone()], "agent_reported"));
            cases.push(resume_case(&format!("{item}, old row"), vec![pass.clone(), without_verdict(follow_up)], "agent_reported"));
        }
        cases.push(resume_case("a clean commit", vec![pass.clone(), archive.parts("clean")], "verified_by_check"));
        cases.push(resume_case("a clean commit, old row", vec![pass, without_verdict(archive.parts("clean"))], "verified_by_check"));
        assert_resume_evidence(cases);
    }

    #[test]
    fn an_upgrade_never_moves_an_old_passing_check_past_a_later_claim() {
        let upgrade = upgrade_after_the_source_touches_an_old_check();
        let last_pre_branch_seq = upgrade.pre_branch_records.iter().map(|record| record["seq"].as_i64().unwrap()).max().unwrap();
        let mut rows = upgrade.pre_branch_records.clone();
        rows.extend(upgrade.archive.records.iter().filter(|record| record["seq"].as_i64().unwrap() > last_pre_branch_seq).cloned());
        let server = server();
        server.load(&rows);
        let request = ResumeRequest {
            project: PROJECT.to_string(),
            since_seq: None,
            thread_id: String::new(),
            limit: 50,
            max_bytes: 32_000,
            scan_limit: resume::MAX_SCANNED_ROWS,
        };
        let resume = resume::build_resume(&server.store, &request).unwrap();
        let claim = resume["completed"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["text"].as_str().is_some_and(|text| text.contains("upgrade case is finished")))
            .unwrap_or_else(|| panic!("no completed claim in {resume}"));
        assert_eq!(claim["evidence"], json!("agent_reported"));
    }

    fn without_fields(parts: Vec<Map<String, Value>>, field: &str) -> Vec<Map<String, Value>> {
        parts
            .into_iter()
            .map(|mut part| {
                part.remove(field);
                part
            })
            .collect()
    }

    #[test]
    fn the_server_store_adds_the_verdict_columns_to_an_older_database_and_keeps_old_rows_readable() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("old.sqlite");
        {
            let con = Connection::open(&db_path).unwrap();
            con.execute_batch(
                "create table chunks(
                    seq integer primary key, chunk_id text unique not null, content_sha256 text not null,
                    generation text not null, kind text not null, thread_id text, parent_thread_id text,
                    project_id text, project_title text, workspace_root text, run_id text, item_id text,
                    provider text, model text, tool_name text, status text, file_paths text, created_at text,
                    updated_at text, token_estimate int, raw_ref text, text text not null
                );
                insert into chunks(seq, chunk_id, content_sha256, generation, kind, text) values(1, 'old', 'h', 'g', 'command_execution', 'kept');",
            )
            .unwrap();
        }
        for _ in 0..2 {
            let store = MemoryStore::open(&db_path, &tmp.path().join("old.usearch"), 16, 1).unwrap();
            let row: (String, Option<i64>, Option<String>) = store
                .writer()
                .query_row("select text, oracle_rules, check_verdict from chunks where seq = 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap();
            assert_eq!(row, ("kept".to_string(), None, None));
        }
    }
}
