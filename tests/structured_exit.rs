use serde_json::{json, Map, Value};
use tabularium::catalog::{extract_action_record, parse_json_field};
use std::borrow::Cow;
use tabularium::check_evidence::{self, CheckRun, CommandRun, Unproven};
use tabularium::command_facts::{CommandFacts, OutputSignals, OutputTail, PayloadExit, OUTPUT_PREVIEW_CHARS, OUTPUT_TAIL_CHARS};
use tabularium::resolution::{self, Resolution, Step};
use tabularium::text::char_len;

const COMMAND: &str = "cargo test --locked";

fn payload_of(input: &str, output: Value, extra: Value) -> Map<String, Value> {
    let mut payload = json!({"input": input, "output": output, "title": "run"});
    if let (Value::Object(target), Value::Object(more)) = (&mut payload, extra) {
        target.extend(more);
    }
    payload.as_object().cloned().unwrap()
}

fn row_of(payload: &Map<String, Value>) -> Map<String, Value> {
    let mut row = Map::new();
    row.insert("type".into(), json!("command_execution"));
    row.insert("status".into(), json!("completed"));
    row.insert("turn_item_id".into(), json!("item-1"));
    row.insert("payload_json".into(), json!(Value::Object(payload.clone()).to_string()));
    row
}

struct Archived {
    chunk_text: String,
    facts: CommandFacts,
}

fn archived(input: &str, output: Value, extra: Value) -> Archived {
    let payload = payload_of(input, output, extra);
    let row = row_of(&payload);
    let chunk_text = extract_action_record(&row).2;
    let facts = CommandFacts::from_payload(&parse_json_field(row.get("payload_json").unwrap()));
    Archived { chunk_text, facts }
}

fn verdict(archive: &Archived) -> CheckRun {
    let chunk = check_evidence::parse_command_chunk(&archive.chunk_text).expect("a command chunk");
    check_evidence::evaluate_with(
        &CommandRun { command: &chunk.command, status: "completed", output: &chunk.output, workspace_root: "" },
        &archive.facts,
    )
}

fn verdict_without_facts(archive: &Archived) -> CheckRun {
    let chunk = check_evidence::parse_command_chunk(&archive.chunk_text).expect("a command chunk");
    check_evidence::evaluate(&CommandRun { command: &chunk.command, status: "completed", output: &chunk.output, workspace_root: "" })
}

fn passed(verdict: &CheckRun) -> bool {
    matches!(verdict, CheckRun::Passed { .. })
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
            text.push_str("\nfailures:\n\n---- case_number_5 stdout ----\nthread 'case_number_5' panicked at tests/x.rs:9:5:\nassertion failed\n\nfailures:\n    case_number_5\n\n");
            text.push_str("test result: FAILED. 11 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n");
        } else {
            text.push_str("\ntest result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n");
        }
    }
    text
}

#[test]
fn a_long_passing_cargo_test_with_payload_exit_code_zero_becomes_passed() {
    let output = cargo_test_run(8, None);
    assert!(char_len(&output) > OUTPUT_TAIL_CHARS);
    let archive = archived(COMMAND, json!(output), json!({"exitCode": 0}));
    assert!(archive.chunk_text.contains("[+"), "the chunk preview must be cut");
    assert!(archive.facts.tail.as_ref().is_some_and(|tail| !tail.whole));
    assert!(passed(&verdict(&archive)), "{:?}", archive.facts);
}

#[test]
fn the_same_long_chunk_without_fields_behaves_exactly_as_before() {
    let archive = archived(COMMAND, json!(cargo_test_run(8, None)), json!({"exitCode": 0}));
    assert_eq!(verdict_without_facts(&archive), CheckRun::Unproven(Unproven::Truncated));
    let no_facts = Archived { chunk_text: archive.chunk_text.clone(), facts: CommandFacts::NONE };
    assert_eq!(verdict(&no_facts), verdict_without_facts(&archive));
}

#[test]
fn a_long_passing_cargo_test_without_any_exit_code_stays_unproven() {
    let archive = archived(COMMAND, json!(cargo_test_run(8, None)), json!({}));
    assert!(archive.facts.tail.is_some());
    assert!(!passed(&verdict(&archive)));
    assert_eq!(verdict(&archive), CheckRun::Unproven(Unproven::Truncated));
}

#[test]
fn a_medium_output_kept_whole_is_judged_as_the_full_output() {
    let cases = "test padding_line_of_output ... ok\n".repeat(45);
    let honest = format!("running 45 tests\n{cases}\ntest result: ok. 45 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n");
    assert!(char_len(&honest) > OUTPUT_PREVIEW_CHARS && char_len(&honest) <= OUTPUT_TAIL_CHARS);
    let archive = archived(COMMAND, json!(honest), json!({"exitCode": 0}));
    assert!(archive.facts.tail.as_ref().is_some_and(|tail| tail.whole));
    assert!(passed(&verdict(&archive)));

    let miscounted = format!("running 45 tests\n{cases}\ntest result: ok. 44 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n");
    let archive = archived(COMMAND, json!(miscounted), json!({"exitCode": 0}));
    assert_eq!(verdict(&archive), CheckRun::Unproven(Unproven::MissingSummary));

    let without_code = archived(COMMAND, json!(honest), json!({}));
    assert!(without_code.facts.tail.is_some());
    assert!(passed(&verdict(&without_code)), "a whole output with a complete summary is judged like any short output");
    let failing_code = archived(COMMAND, json!(honest), json!({"exitCode": 101}));
    assert_eq!(verdict(&failing_code), CheckRun::Failed);
}

#[test]
fn a_cut_tail_that_does_not_end_on_a_complete_result_is_not_passed() {
    let mut output = cargo_test_run(8, None);
    output.push_str("     Running tests/suite_9.rs (target/debug/deps/suite_9-0a1b2c)\n\nrunning 12 tests\ntest suite_9::case_0 ... ok\n");
    let archive = archived(COMMAND, json!(output), json!({"exitCode": 0}));
    assert!(!passed(&verdict(&archive)));

    let mut unmatched_header = cargo_test_run(8, None);
    unmatched_header.push_str("running 2 tests\n");
    let archive = archived(COMMAND, json!(unmatched_header), json!({"exitCode": 0}));
    assert!(!passed(&verdict(&archive)));
}

#[test]
fn a_cut_tail_whose_result_counts_disagree_with_its_header_is_not_passed() {
    let mut output = cargo_test_run(8, None);
    output.push_str("running 12 tests\ntest x ... ok\n\ntest result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n");
    let archive = archived(COMMAND, json!(output), json!({"exitCode": 0}));
    assert!(!passed(&verdict(&archive)));
}

#[test]
fn a_failed_result_in_the_cut_tail_is_failed_even_with_exit_zero() {
    let output = cargo_test_run(8, Some(7));
    let archive = archived(COMMAND, json!(output), json!({"exitCode": 0}));
    assert_eq!(verdict(&archive), CheckRun::Failed);
}

#[test]
fn a_payload_exit_code_other_than_zero_is_never_passed_whatever_the_text_says() {
    let passing_text = cargo_test_run(8, None);
    let short_passing = "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out";
    for code in [1, 101, -11] {
        for output in [passing_text.as_str(), short_passing] {
            let archive = archived(COMMAND, json!(output), json!({"exitCode": code}));
            assert_eq!(archive.facts.exit, Some(PayloadExit::Code(code)));
            assert_eq!(verdict(&archive), CheckRun::Failed, "exit {code}, {} chars", char_len(output));
        }
    }
}

#[test]
fn conflicting_or_unreadable_payload_exit_keys_are_never_passed() {
    let output = cargo_test_run(8, None);
    let short_passing = "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out";
    let conflicts = [
        json!({"exitCode": 0, "exit_code": 1}),
        json!({"exitCode": 0, "item": {"exitCode": 1}}),
        json!({"exitCode": 1, "item": {"exit_code": 2}}),
        json!({"exitCode": "0"}),
        json!({"exitCode": 0.0}),
        json!({"exitCode": 0, "item": {"exit_code": "x"}}),
        json!({"exitCode": 18446744073709551615u64}),
    ];
    for extra in conflicts {
        for body in [output.as_str(), short_passing] {
            let archive = archived(COMMAND, json!(body), extra.clone());
            assert_eq!(archive.facts.exit, Some(PayloadExit::Conflicting), "{extra}");
            assert!(!passed(&verdict(&archive)), "{extra}");
        }
    }
    let agreeing = archived(COMMAND, json!(output), json!({"exitCode": 0, "item": {"exit_code": 0}}));
    assert_eq!(agreeing.facts.exit, Some(PayloadExit::Code(0)));
    assert!(passed(&verdict(&agreeing)));
}

#[test]
fn a_text_header_that_disagrees_with_the_payload_exit_code_is_never_passed() {
    let body = "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out";
    for (header_code, payload_code) in [(1, 0), (0, 1), (101, 0), (0, 101)] {
        let output = format!("Command exited with code {header_code}.\n\nCommand output:\n{body}");
        let archive = archived(COMMAND, json!(output), json!({"exitCode": payload_code}));
        assert!(!passed(&verdict(&archive)), "header {header_code}, payload {payload_code}");
    }
    let agreeing = archived(COMMAND, json!(format!("Command exited with code 0.\n\nCommand output:\n{body}")), json!({"exitCode": 0}));
    assert!(passed(&verdict(&agreeing)));
}

#[test]
fn a_zero_header_in_the_text_and_a_nonzero_payload_code_are_a_conflict_not_a_pass() {
    let output = format!("Command exited with code 0.\n\nCommand output:\n{}", cargo_test_run(8, None));
    let archive = archived(COMMAND, json!(output), json!({"exitCode": 2}));
    assert_eq!(verdict(&archive), CheckRun::Unproven(Unproven::ConflictingExit));
    let archive = archived("tsc --noEmit", json!("Command exited with code 0.\n\nNo output from the command."), json!({"exitCode": 3}));
    assert!(!passed(&verdict(&archive)));
}

#[test]
fn exit_code_only_tools_pass_on_a_payload_zero_even_without_output() {
    let silent = archived("tsc --noEmit", Value::Null, json!({"exitCode": 0}));
    assert!(passed(&verdict(&silent)));
    let unknown = archived("tsc --noEmit", Value::Null, json!({}));
    assert!(!passed(&verdict(&unknown)));
    let failing = archived("tsc --noEmit", Value::Null, json!({"exitCode": 2}));
    assert_eq!(verdict(&failing), CheckRun::Failed);
}

#[test]
fn a_long_exit_code_only_check_needs_the_payload_zero_and_no_empty_scope_notice() {
    let noise = "src/a.py: ok\n".repeat(300);
    let archive = archived("ruff check .", json!(format!("{noise}All checks passed!\n")), json!({"exitCode": 0}));
    assert!(passed(&verdict(&archive)), "{:?}", verdict(&archive));
    let without_code = archived("ruff check .", json!(format!("{noise}All checks passed!\n")), json!({}));
    assert!(!passed(&verdict(&without_code)));
    let empty_scope = archived("ruff check .", json!(format!("{noise}warning: no python files found\n")), json!({"exitCode": 0}));
    assert!(!passed(&verdict(&empty_scope)));
}

#[test]
fn long_pytest_clippy_and_go_runs_pass_only_with_a_payload_zero() {
    let pytest_output = format!("{}\n===== 412 passed in 8.31s =====\n", "tests/test_x.py ..........\n".repeat(120));
    let clippy_output = format!("{}    Finished `dev` profile [unoptimized + debuginfo] target(s) in 4.2s\n", "    Checking dep v1.0.0\n".repeat(150));
    let go_output = format!("{}ok  \texample.com/svc\t0.412s\n", "ok  \texample.com/other\t0.100s\n".repeat(80));
    let cases = [("pytest -q", pytest_output), ("cargo clippy --locked --all-targets -- -D warnings", clippy_output), ("go test ./...", go_output)];
    for (command, output) in cases {
        let with_zero = archived(command, json!(output), json!({"exitCode": 0}));
        assert!(passed(&verdict(&with_zero)), "{command}: {:?}", verdict(&with_zero));
        let without = archived(command, json!(output), json!({}));
        assert!(!passed(&verdict(&without)), "{command}");
        let failing = archived(command, json!(output), json!({"exitCode": 1}));
        assert_eq!(verdict(&failing), CheckRun::Failed, "{command}");
    }
}

#[test]
fn a_denied_warning_in_the_cut_head_keeps_a_long_clippy_run_unproven() {
    let output = format!("warning: unused variable `x`\n{}    Finished `dev` profile [unoptimized + debuginfo] target(s) in 4.2s\n", "    Checking dep v1.0.0\n".repeat(150));
    let archive = archived("cargo clippy --locked --all-targets -- -D warnings", json!(output), json!({"exitCode": 0}));
    assert!(!passed(&verdict(&archive)));
}

fn rsa_private_key() -> String {
    let body: Vec<String> = (0..26).map(|line| "MIIEowIBAAKCAQEA3Zq0mTqPwLx9RkVb7NfGhJuYtCe5sXdIoPaLz1QwErTyUiOp".chars().cycle().skip(line * 7).take(64).collect::<String>()).collect();
    format!("-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----", body.join("\n"))
}

const BARE_JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJVadQssw5c";

fn tail_of(output: &str) -> OutputTail {
    let archive = archived(COMMAND, json!(output), json!({"exitCode": 0}));
    archive.facts.tail.expect("a tail")
}

fn assert_no_fragment_of(tail: &str, secret: &str, minimum: usize) {
    let chars: Vec<char> = secret.chars().collect();
    for start in 0..chars.len().saturating_sub(minimum) {
        let fragment: String = chars[start..start + minimum].iter().collect();
        assert!(!tail.contains(&fragment), "tail leaks `{fragment}`");
    }
}

#[test]
fn an_rsa_private_key_straddling_the_tail_start_never_reaches_the_tail() {
    let key = rsa_private_key();
    let after = "tail line of ordinary output\n".repeat(20);
    for before_chars in [1600usize, 1700, 1800, 1900, 2000, 2200] {
        let before = "x".repeat(before_chars) + "\n";
        let output = format!("{before}{key}\n{after}");
        let tail = tail_of(&output);
        assert!(!tail.whole);
        assert!(!tail.text.contains("PRIVATE KEY-----\n"), "{before_chars}");
        assert_no_fragment_of(&tail.text, key.lines().nth(5).unwrap(), 12);
        assert_no_fragment_of(&tail.text, key.lines().nth(20).unwrap(), 12);
    }
}

fn filler_lines(length: usize) -> String {
    let mut text = String::new();
    while text.len() + 50 <= length {
        text.push_str(&"q".repeat(49));
        text.push('\n');
    }
    text
}

#[test]
fn a_bare_jwt_straddling_the_tail_start_never_reaches_the_tail() {
    for lead in ["", "token=", "Authorization: Bearer "] {
        for shift in 1..BARE_JWT.len() {
            let suffix = format!("\n{}", filler_lines(OUTPUT_TAIL_CHARS - shift - 1));
            let output = format!("{}{lead}{BARE_JWT}{suffix}", "y\n".repeat(400));
            let tail = tail_of(&output);
            assert!(!tail.whole);
            assert!(!tail.text.contains("eyJ"), "lead {lead:?} shift {shift}");
            assert_no_fragment_of(&tail.text, BARE_JWT, 10);
        }
    }
}

#[test]
fn a_bare_jwt_on_the_first_lines_of_the_tail_is_kept_only_as_a_marker() {
    let mut markers_seen = 0;
    for padding in 0..60 {
        let suffix = filler_lines(OUTPUT_TAIL_CHARS - 14 - 1 - padding);
        let output = format!("{}{BARE_JWT}\n{suffix}", "y\n".repeat(400));
        let tail = tail_of(&output);
        assert!(!tail.text.contains("eyJ"), "padding {padding}");
        assert_no_fragment_of(&tail.text, BARE_JWT, 10);
        markers_seen += usize::from(tail.text.contains("[REDACTED:JWT]"));
    }
    assert!(markers_seen > 0, "the cut never landed next to the token, so the case proves nothing");
}

#[test]
fn the_tail_is_cut_on_a_line_boundary_and_ends_where_the_output_ends() {
    let lines: Vec<String> = (0..400).map(|number| format!("line number {number:04} of the long output")).collect();
    let output = lines.join("\n") + "\n";
    let tail = tail_of(&output);
    assert!(!tail.whole);
    assert!(output.ends_with(&tail.text));
    assert!(char_len(&tail.text) <= OUTPUT_TAIL_CHARS);
    assert!(tail.text.starts_with("line number "));
    let before = &output[..output.len() - tail.text.len()];
    assert!(before.ends_with('\n'));
}

#[test]
fn an_unbroken_giant_line_has_no_tail_and_stays_unproven() {
    let output = "a".repeat(5000);
    let archive = archived(COMMAND, json!(output), json!({"exitCode": 0}));
    assert_eq!(archive.facts.tail, None);
    assert_eq!(archive.facts.exit, Some(PayloadExit::Code(0)));
    assert!(!passed(&verdict(&archive)));
}

#[test]
fn short_outputs_and_non_command_rows_carry_no_tail() {
    let short = archived(COMMAND, json!("running 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"), json!({"exitCode": 0}));
    assert_eq!(short.facts, CommandFacts { exit: Some(PayloadExit::Code(0)), tail: None });
    let nothing = archived(COMMAND, json!("ok"), json!({}));
    assert!(nothing.facts.is_none());
}

#[test]
fn the_chunk_text_and_its_budget_are_byte_identical_to_the_plain_preview() {
    let output = cargo_test_run(8, None);
    let expected_preview: String = output.chars().take(1200).collect();
    let omitted = char_len(&output) - 1200;
    let expected = format!("[command_execution] (completed): run\nInput: {COMMAND}\nOutput: {expected_preview}... [+{omitted} chars]");
    for extra in [json!({}), json!({"exitCode": 0}), json!({"exitCode": 101, "item": {"exit_code": 101}})] {
        let archive = archived(COMMAND, json!(output), extra);
        assert_eq!(archive.chunk_text, expected);
    }
}

#[test]
fn exit_code_is_taken_from_item_level_keys_too() {
    let output = cargo_test_run(8, None);
    for extra in [json!({"exit_code": 0}), json!({"item": {"exitCode": 0}}), json!({"item": {"exit_code": 0}})] {
        let archive = archived(COMMAND, json!(output), extra.clone());
        assert!(passed(&verdict(&archive)), "{extra}");
    }
}

#[test]
fn a_follow_up_with_a_nonzero_or_conflicting_payload_exit_code_is_never_inert() {
    let chunk = "[command_execution] (completed): status\nInput: git status\nOutput: On branch main\nnothing to commit";
    let inert = |facts: &CommandFacts| check_evidence::is_inert_follow_up_with(chunk, "git status", "completed", facts);
    assert!(check_evidence::is_inert_follow_up(chunk, "git status", "completed"));
    assert!(inert(&CommandFacts::NONE));
    assert!(inert(&CommandFacts { exit: Some(PayloadExit::Code(0)), tail: None }));
    for exit in [PayloadExit::Code(1), PayloadExit::Code(-11), PayloadExit::Code(128), PayloadExit::Conflicting] {
        assert!(!inert(&CommandFacts { exit: Some(exit), tail: None }), "{exit:?}");
    }
    let failing_tail = CommandFacts { exit: Some(PayloadExit::Code(0)), tail: Some(OutputTail { text: "fatal: bad\nCommand timed out\n".into(), whole: false, signals: None }) };
    assert!(!inert(&failing_tail));
}

#[test]
fn facts_round_trip_through_their_column_values() {
    let cases = [
        CommandFacts::NONE,
        CommandFacts { exit: Some(PayloadExit::Code(0)), tail: None },
        CommandFacts { exit: Some(PayloadExit::Code(-11)), tail: Some(OutputTail { text: "t".into(), whole: true, signals: None }) },
        CommandFacts { exit: Some(PayloadExit::Conflicting), tail: Some(OutputTail { text: "t".into(), whole: false, signals: None }) },
        CommandFacts { exit: None, tail: Some(OutputTail { text: "t".into(), whole: false, signals: None }) },
        CommandFacts { exit: Some(PayloadExit::Code(0)), tail: Some(OutputTail { text: "t".into(), whole: false, signals: Some(OutputSignals::WARNING.with(OutputSignals::ZERO_FILES)) }) },
    ];
    for facts in cases {
        let values = facts.values();
        let restored = CommandFacts::from_values(values.exit_code, values.exit_conflict, values.output_tail.map(str::to_string), values.output_tail_whole, values.output_signals);
        assert_eq!(restored, facts);
    }
}

const OK_RESULT: &str = "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";

fn clippy_run_with_middle(middle: &str) -> String {
    let head = "    Checking dep v1.0.0\n".repeat(60);
    let body = "    Checking dep v1.0.0\n".repeat(150);
    format!("{head}{middle}{body}    Finished `dev` profile [unoptimized + debuginfo] target(s) in 4.2s\n")
}

fn assert_middle_is_unseen(archive: &Archived, middle: &str) {
    let output_start = archive.chunk_text.find("Output: ").unwrap() + "Output: ".len();
    assert!(!archive.chunk_text[output_start..].contains(middle.trim()), "the middle line must not reach the preview");
    let tail = archive.facts.tail.as_ref().expect("a tail");
    assert!(!tail.whole && !tail.text.contains(middle.trim()), "the middle line must not reach the tail");
}

#[test]
fn a_harness_truncation_marker_inside_the_cut_preview_keeps_a_long_run_unproven() {
    for marker in ["[output truncated]", "... 500 more lines", "[+40 chars]"] {
        let output = format!("{marker}\n{}", cargo_test_run(8, None));
        let archive = archived(COMMAND, json!(output), json!({"exitCode": 0}));
        assert!(archive.facts.tail.as_ref().is_some_and(|tail| !tail.whole));
        assert_eq!(verdict(&archive), CheckRun::Unproven(Unproven::Truncated), "{marker}");
    }
}

#[test]
fn a_clippy_warning_only_in_the_unseen_middle_keeps_a_denied_warnings_run_unproven() {
    let middle = "warning: unused variable `x`\n";
    let archive = archived("cargo clippy --all-targets -- -D warnings", json!(clippy_run_with_middle(middle)), json!({"exitCode": 0}));
    assert_middle_is_unseen(&archive, middle);
    assert!(!passed(&verdict(&archive)), "{:?}", verdict(&archive));
    let clean = archived("cargo clippy --all-targets -- -D warnings", json!(clippy_run_with_middle("")), json!({"exitCode": 0}));
    assert!(passed(&verdict(&clean)), "{:?}", verdict(&clean));
    let warnings_allowed = archived("cargo clippy --all-targets", json!(clippy_run_with_middle(middle)), json!({"exitCode": 0}));
    assert!(passed(&verdict(&warnings_allowed)), "{:?}", verdict(&warnings_allowed));
}

#[test]
fn a_harness_truncation_marker_only_in_the_unseen_middle_keeps_a_cargo_test_run_unproven() {
    let output = format!("{}... 500 more lines\n{}", cargo_test_run(4, None), cargo_test_run(4, None));
    let archive = archived(COMMAND, json!(output), json!({"exitCode": 0}));
    assert_middle_is_unseen(&archive, "... 500 more lines");
    assert_eq!(verdict(&archive), CheckRun::Unproven(Unproven::Truncated));
}

#[test]
fn a_failed_result_only_in_the_unseen_middle_is_failed_even_with_exit_zero() {
    let archive = archived(COMMAND, json!(cargo_test_run(8, Some(3))), json!({"exitCode": 0}));
    assert_middle_is_unseen(&archive, "test result: FAILED");
    assert_eq!(verdict(&archive), CheckRun::Failed);
}

#[test]
fn an_empty_scope_notice_only_in_the_unseen_middle_keeps_an_exit_code_only_check_unproven() {
    let noise = "src/a.py: ok\n".repeat(200);
    let output = format!("{noise}warning: no python files found\n{noise}All checks passed!\n");
    let archive = archived("ruff check .", json!(output), json!({"exitCode": 0}));
    assert_middle_is_unseen(&archive, "no python files found");
    assert!(!passed(&verdict(&archive)));
}

#[test]
fn a_pytest_error_only_in_the_unseen_middle_keeps_a_long_pytest_run_unproven() {
    let dots = "tests/test_x.py ..........\n".repeat(60);
    let output = format!("{dots}ERROR collecting tests/test_y.py\n{}\n===== 412 passed in 8.31s =====\n", "tests/test_z.py ..........\n".repeat(120));
    let archive = archived("pytest -q", json!(output), json!({"exitCode": 0}));
    assert_middle_is_unseen(&archive, "ERROR collecting");
    assert!(!passed(&verdict(&archive)));
}

#[test]
fn a_cut_tail_without_scanned_signals_is_never_passed() {
    let archive = archived(COMMAND, json!(cargo_test_run(8, None)), json!({"exitCode": 0}));
    assert!(passed(&verdict(&archive)));
    let tail = archive.facts.tail.clone().expect("a tail");
    let unscanned = CommandFacts { exit: archive.facts.exit, tail: Some(OutputTail { text: tail.text, whole: false, signals: None }) };
    let legacy_row = Archived { chunk_text: archive.chunk_text.clone(), facts: unscanned };
    assert_eq!(verdict(&legacy_row), CheckRun::Unproven(Unproven::Truncated));
}

#[test]
fn a_conflicting_payload_exit_never_downgrades_a_nonzero_text_header() {
    let body = "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out";
    let conflicts = [json!({"exitCode": 0, "exit_code": 1}), json!({"exitCode": "x"}), json!({"exitCode": 0, "item": {"exit_code": 2}})];
    for header_code in [1, 101] {
        let output = format!("Command exited with code {header_code}.\n\nCommand output:\n{body}");
        for extra in &conflicts {
            let archive = archived(COMMAND, json!(output), extra.clone());
            assert_eq!(archive.facts.exit, Some(PayloadExit::Conflicting), "{extra}");
            assert_eq!(verdict(&archive), CheckRun::Failed, "header {header_code}, {extra}");
        }
    }
    let zero_header = format!("Command exited with code 0.\n\nCommand output:\n{body}");
    let archive = archived(COMMAND, json!(zero_header), conflicts[0].clone());
    assert_eq!(verdict(&archive), CheckRun::Unproven(Unproven::ConflictingExit));
}

#[test]
fn only_the_first_result_line_of_a_cut_tail_may_lack_its_running_header() {
    let padding = "test padding_line_of_output ... ok\n".repeat(100);
    let one_orphan = format!("{padding}{OK_RESULT}");
    let archive = archived(COMMAND, json!(one_orphan), json!({"exitCode": 0}));
    assert!(archive.facts.tail.as_ref().is_some_and(|tail| !tail.whole));
    assert!(passed(&verdict(&archive)), "{:?}", verdict(&archive));

    let two_orphans = format!("{padding}{OK_RESULT}\ntest later_case ... ok\n{OK_RESULT}");
    let archive = archived(COMMAND, json!(two_orphans), json!({"exitCode": 0}));
    assert!(archive.facts.tail.as_ref().is_some_and(|tail| !tail.whole));
    assert_eq!(verdict(&archive), CheckRun::Unproven(Unproven::MissingSummary));

    let orphan_after_a_headed_block = format!("{padding}running 5 tests\n{OK_RESULT}\ntest later_case ... ok\n{OK_RESULT}");
    let archive = archived(COMMAND, json!(orphan_after_a_headed_block), json!({"exitCode": 0}));
    assert!(!passed(&verdict(&archive)));
}

#[test]
fn output_is_read_only_from_the_top_level_field_the_chunk_text_is_built_from() {
    let nested = json!({"item": {"output": cargo_test_run(8, None), "exitCode": 0}});
    let archive = archived(COMMAND, Value::Null, nested);
    assert!(!archive.chunk_text.contains("Output:"));
    assert_eq!(archive.facts.tail, None);
    assert_eq!(archive.facts.exit, Some(PayloadExit::Code(0)));
    assert!(!passed(&verdict(&archive)));
}

fn classification_with(facts: &CommandFacts, chunk_text: &str) -> Resolution {
    let chunk = check_evidence::parse_command_chunk(chunk_text).expect("a command chunk");
    let identity = check_evidence::identify(&chunk.command, "").expect("a check");
    let paths = vec!["src/lib.rs".to_string()];
    let steps = [
        Step::Edit { paths: &paths, diff: "+fn frobnicate() {}" },
        Step::Command {
            command: &chunk.command,
            status: "completed",
            output: &chunk.output,
            chunk_text: Cow::Borrowed(chunk_text),
            workspace_root: "",
            at: "2026-12-16T10:00:00Z",
            seq: 2,
            facts,
        },
    ];
    resolution::classify(Some(&identity), &steps).resolution
}

#[test]
fn classify_verifies_a_cut_check_only_through_its_structured_facts() {
    let output = cargo_test_run(8, None);
    let with_zero = archived(COMMAND, json!(output), json!({"exitCode": 0}));
    assert!(!with_zero.facts.is_none());
    assert_eq!(classification_with(&with_zero.facts, &with_zero.chunk_text), Resolution::Verified);
    assert_ne!(classification_with(&CommandFacts::NONE, &with_zero.chunk_text), Resolution::Verified);
    for extra in [json!({}), json!({"exitCode": 1}), json!({"exitCode": 0, "exit_code": 1})] {
        let archive = archived(COMMAND, json!(output), extra.clone());
        assert_ne!(classification_with(&archive.facts, &archive.chunk_text), Resolution::Verified, "{extra}");
    }
    let middle_failure = archived(COMMAND, json!(cargo_test_run(8, Some(3))), json!({"exitCode": 0}));
    assert_ne!(classification_with(&middle_failure.facts, &middle_failure.chunk_text), Resolution::Verified);
}

#[test]
fn the_cut_preview_and_the_tail_are_checked_directly_even_when_the_scanned_signals_are_clean() {
    let clean_signals = |tail: &OutputTail| Some(OutputTail { signals: Some(OutputSignals::default()), ..tail.clone() });
    let marked_preview = archived(COMMAND, json!(format!("[output truncated]\n{}", cargo_test_run(8, None))), json!({"exitCode": 0}));
    let tail = marked_preview.facts.tail.clone().expect("a tail");
    let forged = Archived { chunk_text: marked_preview.chunk_text.clone(), facts: CommandFacts { exit: marked_preview.facts.exit, tail: clean_signals(&tail) } };
    assert_eq!(verdict(&forged), CheckRun::Unproven(Unproven::Truncated));

    let marked_tail = archived(COMMAND, json!(format!("{}... 90 more lines\n", cargo_test_run(8, None))), json!({"exitCode": 0}));
    let tail = marked_tail.facts.tail.clone().expect("a tail");
    let forged = Archived { chunk_text: marked_tail.chunk_text.clone(), facts: CommandFacts { exit: marked_tail.facts.exit, tail: clean_signals(&tail) } };
    assert!(!passed(&verdict(&forged)));

    let honest = archived(COMMAND, json!(cargo_test_run(8, None)), json!({"exitCode": 0}));
    let tail = honest.facts.tail.clone().expect("a tail");
    let clean = Archived { chunk_text: honest.chunk_text.clone(), facts: CommandFacts { exit: honest.facts.exit, tail: clean_signals(&tail) } };
    assert!(passed(&verdict(&clean)), "the preview's own cut marker must not count as a harness marker");
}
