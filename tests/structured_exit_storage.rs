use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};
use std::path::Path;
use tabularium::catalog::{export_new_chunk_segments, open_catalog, sync_entity_chunks, ChunkMeta};
use tabularium::check_evidence::{self, CheckRun, CommandRun};
use tabularium::command_facts::{CommandFacts, OutputTail, PayloadExit};
use tabularium::storage::walk_files;
use tabularium::zstd_compat;

const NOW: &str = "2026-12-16T12:00:00Z";

const LEGACY_CHUNKS_DDL: &str = "create table memory_chunks(
    seq integer primary key autoincrement,
    chunk_id text unique not null,
    content_sha256 text not null,
    redacted int not null default 1,
    kind text not null,
    thread_id text, parent_thread_id text, project_id text, project_title text,
    workspace_root text, run_id text, item_id text, provider text, model text,
    tool_name text, status text, file_paths text, created_at text, updated_at text,
    token_estimate int,
    raw_ref text not null,
    text text not null
);";

fn command_meta(facts: CommandFacts) -> ChunkMeta {
    ChunkMeta { item_id: json!("item-1"), tool_name: json!("command_execution"), status: json!("completed"), command_facts: facts, ..Default::default() }
}

fn cut_facts(code: i64) -> CommandFacts {
    CommandFacts { exit: Some(PayloadExit::Code(code)), tail: Some(OutputTail { text: "line\nlast line\n".into(), whole: false, signals: None }) }
}

fn sync(cat: &Connection, text: &str, facts: CommandFacts) -> (u64, u64) {
    sync_entity_chunks(cat, "raw:1", "t3:act:item-1", "command_execution", "run", text, &command_meta(facts), NOW).unwrap()
}

type StoredFacts = (i64, Option<i64>, Option<i64>, Option<String>, Option<i64>);

fn stored(cat: &Connection) -> Vec<(String, StoredFacts)> {
    let mut statement =
        cat.prepare("select chunk_id, seq, exit_code, exit_conflict, output_tail, output_tail_whole from memory_chunks order by seq").unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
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
    records
}

#[test]
fn an_old_catalog_gains_the_fact_columns_once_and_keeps_its_rows() {
    let tmp = tempfile::tempdir().unwrap();
    {
        let legacy = Connection::open(tmp.path().join("catalog.sqlite")).unwrap();
        legacy.execute_batch(LEGACY_CHUNKS_DDL).unwrap();
        legacy
            .execute("insert into memory_chunks(chunk_id, content_sha256, kind, raw_ref, text) values('old', 'h', 'command_execution', 'r', 'kept')", [])
            .unwrap();
    }
    for _ in 0..2 {
        let cat = open_catalog(tmp.path()).unwrap();
        let rows = stored(&cat);
        assert_eq!(rows, vec![("old".to_string(), (1, None, None, None, None))]);
        let columns: Vec<String> = cat.prepare("pragma table_info(memory_chunks)").unwrap().query_map([], |row| row.get(1)).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(columns.iter().filter(|name| name.as_str() == "output_tail").count(), 1);
    }
}

#[test]
fn only_the_first_part_of_a_split_chunk_carries_the_facts() {
    let tmp = tempfile::tempdir().unwrap();
    let cat = open_catalog(tmp.path()).unwrap();
    let text = "line of ordinary command output\n".repeat(120);
    sync(&cat, &text, cut_facts(0));
    let rows = stored(&cat);
    assert!(rows.len() >= 2, "{} parts", rows.len());
    assert_eq!(rows[0].0, "t3:act:item-1#0");
    assert_eq!(rows[0].1 .1, Some(0));
    assert_eq!(rows[0].1 .3.as_deref(), Some("line\nlast line\n"));
    assert_eq!(rows[0].1 .4, Some(0));
    for (_, (_, exit_code, conflict, tail, whole)) in &rows[1..] {
        assert_eq!((exit_code, conflict, tail, whole), (&None, &None, &None, &None));
    }
}

#[test]
fn a_conflicting_exit_is_stored_as_a_flag_without_a_code() {
    let tmp = tempfile::tempdir().unwrap();
    let cat = open_catalog(tmp.path()).unwrap();
    sync(&cat, "short text", CommandFacts { exit: Some(PayloadExit::Conflicting), tail: None });
    assert_eq!(stored(&cat)[0].1, (1, None, Some(1), None, None));
}

#[test]
fn unchanged_text_with_the_same_facts_keeps_its_row_and_new_facts_rewrite_it() {
    let tmp = tempfile::tempdir().unwrap();
    let cat = open_catalog(tmp.path()).unwrap();
    assert_eq!(sync(&cat, "same text", CommandFacts::NONE), (1, 0));
    let first = stored(&cat);
    assert_eq!(sync(&cat, "same text", CommandFacts::NONE), (0, 1));
    assert_eq!(stored(&cat), first);
    assert_eq!(sync(&cat, "same text", cut_facts(0)), (1, 0));
    let rewritten = stored(&cat);
    assert_eq!(rewritten.len(), 1);
    assert_eq!(rewritten[0].0, first[0].0);
    assert!(rewritten[0].1 .0 > first[0].1 .0, "a rewritten row gets a new seq so sync exports it again");
    assert_eq!(rewritten[0].1 .1, Some(0));
    assert_eq!(sync(&cat, "same text", cut_facts(0)), (0, 1));
}

#[test]
fn exported_segments_carry_the_facts_and_stay_unchanged_for_rows_without_them() {
    let tmp = tempfile::tempdir().unwrap();
    let cat = open_catalog(tmp.path()).unwrap();
    sync_entity_chunks(&cat, "raw:0", "t3:msg:1", "user_message", "t", "plain message", &ChunkMeta::default(), NOW).unwrap();
    sync(&cat, "command text", cut_facts(101));
    export_new_chunk_segments(tmp.path(), &cat).unwrap();
    let records = exported_records(tmp.path());
    assert_eq!(records.len(), 2);
    let message = records.iter().find(|record| record["chunk_id"] == "t3:msg:1").unwrap();
    for key in ["exit_code", "exit_conflict", "output_tail", "output_tail_whole"] {
        assert!(!message.contains_key(key), "{key}");
    }
    let command = records.iter().find(|record| record["chunk_id"] == "t3:act:item-1").unwrap();
    assert_eq!(command["exit_code"], json!(101));
    assert_eq!(command["output_tail"], json!("line\nlast line\n"));
    assert_eq!(command["output_tail_whole"], json!(false));
    assert!(!command.contains_key("exit_conflict"));
    let restored = CommandFacts::from_json(command);
    assert_eq!(restored, cut_facts(101));
    assert_eq!(CommandFacts::from_json(message), CommandFacts::NONE);
}

#[test]
fn the_local_chunk_listing_never_includes_the_facts() {
    let tmp = tempfile::tempdir().unwrap();
    {
        let cat = open_catalog(tmp.path()).unwrap();
        sync(&cat, "command text", cut_facts(0));
    }
    let listed = tabularium::query::iter_memory_chunks(tmp.path(), 0, 10, None, None, true).unwrap();
    assert_eq!(listed.len(), 1);
    let record = listed[0].as_object().unwrap();
    for key in ["exit_code", "exit_conflict", "output_tail", "output_tail_whole"] {
        assert!(!record.contains_key(key), "{key}");
    }
}

fn archive_with_commands(items: &[(&str, Value)]) -> (tempfile::TempDir, std::path::PathBuf) {
    use tabularium::config::DbSource;
    use tabularium::mirror::{self, RunOptions};
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("statev2.sqlite");
    let con = Connection::open(&db).unwrap();
    con.execute_batch(
        "create table projection_projects(project_id text primary key, title text, workspace_root text, created_at text, updated_at text, deleted_at text);
         create table orchestration_v2_projection_threads(thread_id text primary key, project_id text, title text, default_provider text, provider_instance_id text, runtime_mode text, interaction_mode text, branch text, worktree_path text, payload_json text, created_at text, updated_at text, archived_at text, deleted_at text);
         create table orchestration_v2_projection_runs(run_id text primary key, thread_id text, provider_instance_id text, status text, payload_json text, requested_at text, completed_at text, ordinal int);
         create table orchestration_v2_projection_messages(message_id text primary key, thread_id text, run_id text, role text, payload_json text, created_at text, updated_at text);
         create table orchestration_v2_projection_turn_items(turn_item_id text primary key, thread_id text, run_id text, type text, status text, payload_json text, updated_at text);
         create table orchestration_v2_projection_subagents(subagent_id text primary key, thread_id text, child_thread_id text, run_id text, provider text, status text, started_at text, completed_at text, payload_json text);
         insert into projection_projects values('p1','DemoProject','/workspace/demo','2026-12-01T00:00:00Z','2026-12-01T00:00:00Z',null);
         insert into orchestration_v2_projection_threads values('t1','p1','Thread','demo','pi1','auto','default','main',null,'{}','2026-12-01T00:00:00Z','2026-12-01T00:00:00Z',null,null);",
    )
    .unwrap();
    for (id, payload) in items {
        con.execute(
            "insert into orchestration_v2_projection_turn_items values(?,'t1','run0','command_execution','completed',?,'2026-12-01T10:00:01Z')",
            params![id, payload.to_string()],
        )
        .unwrap();
    }
    drop(con);
    let root = tmp.path().join("archive");
    let opts = RunOptions {
        file_sources: Vec::new(),
        db_sources: vec![DbSource::new("t3code", &db, &["projection_*", "orchestration_v2_projection_*"])],
        update_catalog: true,
        redact_ingest: true,
    };
    mirror::run(&root, &opts).unwrap_or_else(|err| panic!("run failed: {err}"));
    (tmp, root)
}

#[test]
fn an_archived_command_row_reaches_the_exported_segment_with_its_facts_and_an_unchanged_chunk_text() {
    let long_output = format!("{}\nrunning 2 tests\ntest a ... ok\ntest b ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n", "padding line of output\n".repeat(200));
    let (_tmp, root) = archive_with_commands(&[
        ("long", json!({"input": "cargo test --locked", "output": long_output, "title": "run", "exitCode": 0})),
        ("clash", json!({"input": "cargo test --locked", "output": "ok", "title": "run", "exitCode": 0, "item": {"exit_code": 1}})),
        ("plain", json!({"input": "git status", "output": "clean", "title": "run"})),
    ]);
    let records = exported_records(&root);
    let by_item = |item: &str| records.iter().find(|record| record["item_id"] == item).unwrap_or_else(|| panic!("{item}"));
    let long = by_item("long");
    assert_eq!(long["exit_code"], json!(0));
    assert_eq!(long["output_tail_whole"], json!(false));
    assert!(long["output_tail"].as_str().unwrap().ends_with("test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"));
    let text = long["text"].as_str().unwrap();
    assert!(text.starts_with("[command_execution] (completed): run\nInput: cargo test --locked\nOutput: padding line of output\n"));
    assert!(text.contains("... [+"));
    let clash = by_item("clash");
    assert_eq!(clash["exit_conflict"], json!(true));
    assert!(!clash.contains_key("exit_code"));
    let plain = by_item("plain");
    for key in ["exit_code", "exit_conflict", "output_tail", "output_tail_whole"] {
        assert!(!plain.contains_key(key), "{key}");
    }
    let facts = CommandFacts::from_json(long);
    assert_eq!(facts.exit, Some(PayloadExit::Code(0)));
}

fn long_mypy_command() -> String {
    let paths: Vec<String> = (0..55).map(|number| format!("src/pkg_a/mod_{number:02}.py")).collect();
    format!("mypy {}", paths.join(" "))
}

fn short_mypy_output(summary: &str) -> String {
    format!("{}{summary}", "note: checked module\n".repeat(52))
}

fn first_part_record(records: &[Map<String, Value>], item: &str) -> Map<String, Value> {
    records
        .iter()
        .find(|record| record["item_id"] == item && record["chunk_id"].as_str().is_some_and(|id| id.ends_with("#0")))
        .unwrap_or_else(|| panic!("no first part for {item}"))
        .clone()
}

fn verdict_of_record(record: &Map<String, Value>) -> CheckRun {
    let chunk = check_evidence::parse_command_chunk(record["text"].as_str().unwrap()).expect("a command chunk");
    let facts = CommandFacts::from_json(record);
    check_evidence::evaluate_with(&CommandRun { command: &chunk.command, status: "completed", output: &chunk.output, workspace_root: "" }, &facts)
}

#[test]
fn a_split_chunk_with_a_short_output_still_carries_the_whole_output_so_a_dropped_summary_cannot_pass() {
    let command = long_mypy_command();
    let empty_scope = short_mypy_output("Success: no issues found in 0 source files");
    let real_scope = short_mypy_output("Success: no issues found in 55 source files");
    assert!(empty_scope.chars().count() <= 1200 && real_scope.chars().count() <= 1200);
    let (_tmp, root) = archive_with_commands(&[
        ("empty", json!({"input": command, "output": empty_scope, "title": "run", "exitCode": 0})),
        ("real", json!({"input": command, "output": real_scope, "title": "run", "exitCode": 0})),
    ]);
    let records = exported_records(&root);
    let empty = first_part_record(&records, "empty");
    assert!(!empty["text"].as_str().unwrap().contains("in 0 source files"), "the summary must fall into a later part");
    assert_eq!(empty["output_tail"], json!(empty_scope));
    assert_eq!(empty["output_tail_whole"], json!(true));
    assert!(!matches!(verdict_of_record(&empty), CheckRun::Passed { .. }), "{:?}", verdict_of_record(&empty));
    let real = first_part_record(&records, "real");
    assert!(matches!(verdict_of_record(&real), CheckRun::Passed { .. }), "{:?}", verdict_of_record(&real));
}

#[test]
fn a_short_output_in_an_unsplit_chunk_still_carries_no_tail() {
    let (_tmp, root) = archive_with_commands(&[("short", json!({"input": "mypy src", "output": "Success: no issues found in 3 source files", "title": "run", "exitCode": 0}))]);
    let records = exported_records(&root);
    let short = records.iter().find(|record| record["item_id"] == "short").unwrap();
    assert!(!short.contains_key("output_tail"));
    assert_eq!(short["exit_code"], json!(0));
}
