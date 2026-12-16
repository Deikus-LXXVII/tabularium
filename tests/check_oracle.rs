use tabularium::check_evidence::{self, check_key, CheckRun, CommandRun, Unproven};

fn run(command: &str, status: &str, output: &str) -> CheckRun {
    check_evidence::evaluate(&CommandRun { command, status, output, workspace_root: "" })
}

fn completed(command: &str, output: &str) -> CheckRun {
    run(command, "completed", output)
}

fn is_passed(verdict: &CheckRun) -> bool {
    matches!(verdict, CheckRun::Passed { .. })
}

fn normalized(command: &str) -> String {
    check_evidence::identify(command, "").unwrap_or_else(|| panic!("not a check: {command}")).normalized
}

const CARGO_TEST_ONE_BINARY: &str = concat!(
    "   Compiling demo v0.1.0 (/work/demo)\n",
    "    Finished `test` profile [unoptimized + debuginfo] target(s) in 1.20s\n",
    "     Running unittests src/lib.rs (target/debug/deps/demo-0a1b2c)\n",
    "\n",
    "running 3 tests\n",
    "test tests::a ... ok\n",
    "test tests::b ... ok\n",
    "test tests::c ... ok\n",
    "\n",
    "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
    "\n",
);

const CARGO_TEST_TWO_BINARIES_AND_DOC_TESTS: &str = concat!(
    "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.10s\n",
    "     Running unittests src/lib.rs (target/debug/deps/demo-0a1b2c)\n",
    "\n",
    "running 2 tests\n",
    "test tests::a ... ok\n",
    "test tests::b ... ignored\n",
    "\n",
    "test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
    "\n",
    "     Running tests/api.rs (target/debug/deps/api-3d4e5f)\n",
    "\n",
    "running 4 tests\n",
    "test one ... ok\n",
    "test two ... ok\n",
    "test three ... ok\n",
    "test four ... ok\n",
    "\n",
    "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
    "\n",
    "   Doc-tests demo\n",
    "\n",
    "running 0 tests\n",
    "\n",
    "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
    "\n",
);

const CARGO_TEST_SECOND_BINARY_HEADER: &str = "     Running tests/api.rs (target/debug/deps/api-3d4e5f)\n\nrunning 5 tests\n";

const PYTEST_PASSED: &str = concat!(
    "============================= test session starts ==============================\n",
    "collected 5 items\n",
    "\n",
    "tests/test_a.py .....                                                     [100%]\n",
    "\n",
    "============================== 5 passed in 0.12s ===============================\n",
);

const GO_TEST_PASSED: &str = "ok  \texample.com/demo/a\t0.012s\n?   \texample.com/demo/b\t[no test files]\nok  \texample.com/demo/c\t(cached)\n";

const CLEAN_EXIT: &str = "Command exited with code 0.\n\nNo output from the command.";

fn exit_zero_with(body: &str) -> String {
    format!("Command exited with code 0.\n\nCommand output:\n{body}")
}

#[test]
fn every_false_pass_found_in_review_is_not_passed() {
    let truncated_second_binary = format!("{CARGO_TEST_ONE_BINARY}{CARGO_TEST_SECOND_BINARY_HEADER}test x ... ok\n... [+3000 chars]");
    let second_binary_cut_mid_summary =
        format!("{CARGO_TEST_ONE_BINARY}{CARGO_TEST_SECOND_BINARY_HEADER}\ntest result: ok. 5 passed; 0 fai");
    let second_binary_cut_after_a_field = format!("{CARGO_TEST_ONE_BINARY}{CARGO_TEST_SECOND_BINARY_HEADER}\ntest result: ok. 5 passed; 0 failed; 0 ign");
    let second_binary_segfault = format!(
        "{CARGO_TEST_ONE_BINARY}{CARGO_TEST_SECOND_BINARY_HEADER}error: test failed, to rerun pass `--test api`\n\nCaused by:\n  process didn't exit successfully: `/x/api` (signal: 11, SIGSEGV: invalid memory reference)\n"
    );
    let second_binary_missing_result = format!("{CARGO_TEST_ONE_BINARY}{CARGO_TEST_SECOND_BINARY_HEADER}test x ... ok\n");
    let unmatched_header_after_result = format!("{CARGO_TEST_ONE_BINARY}{CARGO_TEST_SECOND_BINARY_HEADER}");
    let all_pass = "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s";
    let cases: Vec<(&str, &str, &str)> = vec![
        ("cargo test", "Finished `test` profile\nrunning 40 tests\ntest a ... ok\n... [+9000 chars]", "finished + running header + truncation"),
        ("cargo test", "running 40 tests\ntest a ... ok\ntest b ... ok\n", "cut off before the test result"),
        ("cargo test", "", "empty output"),
        ("cargo test", "Compiling x\nFinished `test` profile", "finished only, no tests"),
        ("cargo test", "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out", "zero tests"),
        ("cargo test", "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n... [+4000 chars]", "result then truncation marker"),
        ("cargo test", "running 3 tests\ntest result: ok. 2 passed; 0 failed", "header and passed count disagree"),
        ("cargo test", "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\nrunning 4 tests\ntest a ... ok", "second header without result"),
        ("cargo test", "test result: ok. 3 passed", "result line without the failed field"),
        ("cargo test", "running 3 tests\ntest result: ok. 3 passed; 0 failed\nwarning: something trailing", "text after the last result"),
        ("cargo test", "test result: ok. 3 passed; 0 failed\nthread 'x' panicked at src/a.rs:1", "panic after ok result"),
        ("cargo test", "running 3 tests\n... [+4000 chars]", "marker only"),
        ("cargo build", "", "empty cargo build"),
        ("cargo check", "", "empty cargo check"),
        ("cargo build", "Compiling x\nCompiling y", "cargo build without Finished"),
        ("cargo build", "Finished `dev` profile\nCompiling more", "Finished is not the last line"),
        ("cargo clippy -- -D warnings", "warning: unused import\nFinished `dev` profile", "clippy -D warnings with a warning"),
        ("pytest", "", "empty pytest"),
        ("pytest", "collected 5 items\n\n..... [100%]\n\n====== 5 passed in 0.0", "pytest cut mid-summary"),
        ("pytest", "collected 5 items\n\n===== 5 passed in 0.12s =====\n... [+900 chars]", "pytest with truncation marker"),
        ("pytest", "============ no tests ran in 0.01s ============", "no tests ran"),
        ("pytest", "collected 0 items\n\n============ no tests ran in 0.01s ============", "collected 0 items"),
        ("pytest", "============ 0 passed in 0.01s ============", "zero passed"),
        ("pytest", "====== 4 passed, 1 deselected in 0.12s ======", "deselected tests"),
        ("pytest", "====== 4 passed, 1 xfailed in 0.12s ======", "xfailed"),
        ("go test ./...", "", "empty go test"),
        ("go test ./...", "ok  \texample.com/demo/a\t0.012s\nok  \texample.com/demo/b", "go output cut mid-line is still ok-looking but last line lacks time"),
        ("go test ./...", "?   \texample.com/demo/b\t[no test files]", "only packages without tests"),
        ("go test ./...", "ok  \texample.com/demo/a\t0.1s [no tests to run]", "no tests to run"),
        ("go test ./...", "ok  \texample.com/demo/a\t0.012s\nFAIL\texample.com/demo/b\t0.5s", "one package failed"),
        ("go test ./...", "ok  \texample.com/demo/a\t0.012s\npanic: boom\n", "go panic"),
        ("go test ./...", "ok  \texample.com/demo/a\t0.012s\nsome trailing log line", "text after the last package line"),
        ("tsc --noEmit", "", "empty tsc"),
        ("tsc --noEmit", "Exit code 0", "free text exit code"),
        ("tsc --noEmit", "exit code: 0", "free text exit code lowercase"),
        ("tsc --noEmit", "exit status 0", "free text exit status"),
        ("vitest run", " \u{2713} src/a.test.ts (3)\n... [+5000 chars]", "vitest check mark plus truncation"),
        ("vitest run", " \u{2713} src/a.test.ts (3)\n Test Files  1 passed (1)", "vitest summary without exit code"),
        ("npm test", "ok", "npm test echoing ok"),
        ("npm test", "> demo@1.0.0 test\n> echo ok\n\nok", "npm script echoing ok"),
        ("npm test", "Tests: 3 passed, 3 total", "jest style summary without exit code"),
        ("jest", "Tests: 3 passed, 3 total\n... [+100 chars]", "jest with truncation"),
        ("eslint .", "", "empty eslint"),
        ("go build ./...", "./main.go:3:2: undefined: thing", "go build diagnostics"),
        ("go vet ./...", "# example.com/demo\n./main.go:7:2: Printf format %d has arg s of wrong type string", "go vet diagnostics"),
        ("flake8 .", "./a.py:1:1: F401 'os' imported but unused", "flake8 diagnostics"),
        ("shellcheck run.sh", "In run.sh line 3:\necho $x\n     ^-- SC2086: Double quote to prevent globbing.", "shellcheck diagnostics"),
        ("make test", "ok", "make echoing ok"),
        ("mypy .", "Success: no issues found in 3 source files", "mypy summary without exit code"),
        ("ruff check .", "All checks passed!", "ruff summary without exit code"),
        ("cargo test", &truncated_second_binary, "multi binary, second one truncated"),
        ("cargo test", &second_binary_cut_mid_summary, "multi binary, cut mid summary"),
        ("cargo test", &second_binary_cut_after_a_field, "multi binary, cut inside the field list"),
        ("cargo test", &second_binary_segfault, "multi binary, second one crashed with SIGSEGV"),
        ("cargo test", &second_binary_missing_result, "multi binary, second one has no result"),
        ("cargo test", &unmatched_header_after_result, "multi binary, header of the second without anything"),
        ("bash -ec 'cargo test'; true", all_pass, "bash -ec then true"),
        ("bash -c 'set -e; cargo test'; echo done", all_pass, "set -e inside bash -c then echo"),
        ("bash -eo pipefail -c 'cargo test' | tail -5", all_pass, "pipefail bash piped to tail"),
        ("set -e; cargo test && echo ok; echo done", all_pass, "set -e with trailing echo"),
        ("set -e; false && cargo test; echo done", all_pass, "set -e with a check that never runs"),
        ("set +e; cargo test; echo done", all_pass, "set +e"),
        ("set -e; set +e; cargo test; echo done", all_pass, "set -e then set +e"),
        ("set +o pipefail; cargo test | tail -5", all_pass, "set +o pipefail"),
        ("set -o pipefail; set +o pipefail; cargo test 2>&1 | tail -5", all_pass, "pipefail turned off again"),
        ("set -o pipefail; cargo test 2>&1 | tail -5", all_pass, "pipefail with a pipe"),
        ("bash -c 'cargo test' _ -e", all_pass, "bash -c with positional arguments"),
        ("true || bash -c 'cd svc && cargo test'", all_pass, "check behind ||"),
        ("true || cargo test", all_pass, "plain check behind ||"),
        ("cargo test || true", all_pass, "check followed by || true"),
        ("cargo test; true", all_pass, "check followed by ; true"),
        ("cargo test &", all_pass, "background check"),
        ("cargo test 2>&1 | tail -20", all_pass, "pipe to tail"),
        ("cargo test | tee out.log", all_pass, "pipe to tee"),
        ("cargo build && cargo test", all_pass, "two checks"),
        ("cd a && cd ../b && cargo test", all_pass, "two cd and a check"),
        ("set -e\nif true; then\n  cargo test\nfi\necho done", all_pass, "multiline if with set -e"),
        ("set -e\nfor d in a b; do\n  cargo test -p $d\ndone", all_pass, "multiline for with set -e"),
        ("cat <<\\EOF\ncargo test\nEOF", all_pass, "heredoc with a backslash terminator"),
        ("cat <<'---'\ncargo test\n---", all_pass, "heredoc with a dash terminator"),
        ("cargo test <<EOF\ninput\nEOF", all_pass, "heredoc fed to the check"),
        ("env -C svc-b cargo test", all_pass, "env with a directory flag"),
        ("env FOO=1 cargo test", all_pass, "env wrapper"),
        ("( cd svc-b && cargo test )", all_pass, "subshell"),
        ("timeout 600 cargo test", all_pass, "timeout wrapper"),
        ("cargo test --locked $EXTRA", all_pass, "variable expansion in arguments"),
        ("cargo test --locked $(echo -- --skip a)", all_pass, "command substitution in arguments"),
        ("cargo test `echo x`", all_pass, "backtick substitution"),
        ("xargs cargo test", all_pass, "xargs"),
        ("cd svc && cargo test; echo $?", all_pass, "echo of status"),
        ("cargo test # && something", all_pass, "comment"),
        ("{ cargo test; }", all_pass, "brace group"),
        ("if cargo test; then echo ok; fi", all_pass, "if condition"),
        ("while ! cargo test; do sleep 1; done", all_pass, "while loop"),
        ("PATH=/tmp/fake cargo test", all_pass, "replaced PATH"),
        ("RUSTC_WRAPPER=/tmp/fake cargo test", all_pass, "replaced compiler"),
        ("cargo test -- --skip flaky", all_pass, "skip filter"),
        ("cargo test -- --ignored", all_pass, "ignored only"),
        ("pytest -k 'not slow'", PYTEST_PASSED, "pytest deselection by keyword"),
        ("SKIP_SLOW=1 cargo test", all_pass, "skip environment"),
        ("PYTEST_ADDOPTS='-k nothing' pytest", PYTEST_PASSED, "pytest options by environment"),
    ];
    for (command, output, why) in cases {
        let verdict = completed(command, output);
        assert!(!is_passed(&verdict), "{why}: {command:?} => {verdict:?}");
    }
}

#[test]
fn commands_that_never_run_the_tests_are_not_checks() {
    for command in [
        "cargo nextest list",
        "cargo nextest list --workspace",
        "go test -list .",
        "go test -list=Test ./...",
        "go test -c",
        "go test -c -o demo.test ./pkg",
        "pytest --fixtures",
        "pytest --collect-only",
        "pytest --version",
        "jest --listTests",
        "cargo test --no-run",
        "cargo test -- --list",
        "cargo test --version",
        "cargo test --help",
        "cargo test --workspace --no-run --locked",
        "vitest --help",
        "cargo test --no-run && cargo test --list",
    ] {
        assert_eq!(completed(command, "running 3 tests\ntest result: ok. 3 passed; 0 failed"), CheckRun::NotACheck, "{command}");
    }
}

#[test]
fn true_passes_stay_passed() {
    let cases: Vec<(&str, String)> = vec![
        ("cargo test", CARGO_TEST_ONE_BINARY.to_string()),
        ("cargo test --locked", CARGO_TEST_ONE_BINARY.to_string()),
        ("cargo test --locked --features server", CARGO_TEST_TWO_BINARIES_AND_DOC_TESTS.to_string()),
        ("cargo test", "running 3 tests\ntest result: ok. 3 passed; 0 failed".to_string()),
        ("cargo test", "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out".to_string()),
        ("cd svc && cargo test", CARGO_TEST_ONE_BINARY.to_string()),
        ("RUST_LOG=1 cargo test", CARGO_TEST_ONE_BINARY.to_string()),
        ("CARGO_TARGET_DIR=/tmp/target CARGO_BUILD_JOBS=4 nice -n 10 cargo test --locked", CARGO_TEST_ONE_BINARY.to_string()),
        ("cd /work/demo && cargo test --locked > build.log 2>&1", CARGO_TEST_ONE_BINARY.to_string()),
        ("cargo test --locked 2>&1", CARGO_TEST_ONE_BINARY.to_string()),
        ("cargo +nightly test", CARGO_TEST_ONE_BINARY.to_string()),
        ("cargo test", exit_zero_with(CARGO_TEST_ONE_BINARY)),
        ("cargo build", "   Compiling demo v0.1.0\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 2.40s\n".to_string()),
        ("cargo check --all-targets", "    Checking demo v0.1.0\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.90s\n".to_string()),
        ("cargo clippy --all-targets -- -D warnings", "    Checking demo v0.1.0\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.10s\n".to_string()),
        ("cargo clippy", "warning: unused variable\n  --> src/a.rs:1:1\n\n    Finished `dev` profile in 1.0s\n".to_string()),
        ("pytest", PYTEST_PASSED.to_string()),
        ("pytest -q", "..... [100%]\n5 passed in 0.12s\n".to_string()),
        ("pytest", "===== 5 passed, 1 skipped, 2 warnings in 0.12s =====".to_string()),
        ("python3 -m pytest tests", "===== 5 passed in 1.12s (0:00:01) =====".to_string()),
        ("uv run pytest -q", "5 passed in 0.12s".to_string()),
        ("pytest -k parser", PYTEST_PASSED.to_string()),
        ("go test ./...", GO_TEST_PASSED.to_string()),
        ("cd svc && go test ./...", "ok  \texample.com/demo\t0.5s\n".to_string()),
        ("tsc --noEmit", CLEAN_EXIT.to_string()),
        ("npm test", exit_zero_with("> demo@1.0.0 test\n> vitest run\n\n Test Files  1 passed (1)\n")),
        ("npm run lint", exit_zero_with("")),
        ("eslint .", CLEAN_EXIT.to_string()),
        ("go vet ./...", CLEAN_EXIT.to_string()),
        ("go build ./...", CLEAN_EXIT.to_string()),
        ("make test", exit_zero_with("all targets are up to date")),
        ("shellcheck run.sh", CLEAN_EXIT.to_string()),
        ("vitest run", exit_zero_with(" \u{2713} src/a.test.ts (3)\n Test Files  1 passed (1)\n")),
    ];
    for (command, output) in &cases {
        let verdict = completed(command, output);
        assert!(is_passed(&verdict), "{command:?} => {verdict:?}");
    }
}

#[test]
fn a_passed_check_reports_its_directory_and_environment() {
    let verdict = completed("cd svc && SOME_FLAG=1 cargo test --locked", CARGO_TEST_ONE_BINARY);
    let identity = verdict.identity().expect("passed");
    assert_eq!(identity.normalized, "cargo test --locked");
    assert_eq!(identity.scope.working_dirs, vec!["svc"]);
    assert_eq!(identity.scope.env, vec![("SOME_FLAG".to_string(), "1".to_string())]);
}

#[test]
fn failure_evidence_gives_failed_for_checks_that_ran() {
    let failed_cases = [
        ("cargo test", "completed", "running 3 tests\ntest a ... FAILED\n\ntest result: FAILED. 2 passed; 1 failed"),
        ("cargo test", "completed", "thread 'main' panicked at src/lib.rs:1"),
        ("cargo test", "completed", "running 5 tests\nerror: test failed\n  process didn't exit successfully (signal: 11, SIGSEGV: invalid memory reference)"),
        ("cargo test", "completed", "Segmentation fault (core dumped)"),
        ("cargo test", "completed", "the suite timed out after 600s"),
        ("cargo test", "completed", "Command exited with code 101.\n\nCommand output:\nrunning 1 test"),
        ("cargo test", "completed", "Command exited with code 1.\n\nNo output from the command."),
        ("cargo test", "failed", ""),
        ("cargo test", "failed", "test result: ok. 3 passed; 0 failed"),
        ("cargo build", "completed", "error[E0432]: unresolved import"),
        ("cargo build", "completed", "Finished `dev` profile\nerror: could not compile `x`"),
        ("tsc", "completed", "a.ts(1,1): error TS1005: ';' expected."),
        ("tsc", "failed", "Command exited with code 2.\n\nCommand output:\na.ts(1,1): error TS1005"),
        ("pytest", "completed", "== 2 failed, 5 passed in 0.3s =="),
        ("pytest", "completed", "ERROR collecting tests/test_a.py\n== 1 error in 0.1s =="),
        ("pytest", "completed", "7 passed\nExit code 1"),
        ("go test ./...", "completed", "--- FAIL: TestX\nFAIL\texample.com/pkg\t0.1s"),
        ("go test ./...", "completed", "panic: runtime error: index out of range"),
        ("mypy .", "completed", "a.py:3: error: bad"),
        ("eslint .", "completed", "\u{2716} 3 problems (3 errors, 0 warnings)"),
        ("cargo test || true", "completed", "running 1 test\ntest a ... FAILED"),
        ("cd svc && cargo test 2>&1 | tail -20", "completed", "test result: FAILED. 0 passed; 1 failed"),
        ("bash -c 'cargo test'", "failed", "boom"),
    ];
    for (command, status, output) in failed_cases {
        assert_eq!(run(command, status, output), CheckRun::Failed, "{command} [{status}] {output}");
    }
}

#[test]
fn a_check_that_may_never_have_run_is_not_failed_by_the_status_alone() {
    for command in ["true || cargo test", "[ -f marker ] || bash -c 'cargo test'", "cargo build || cargo test"] {
        assert_eq!(run(command, "failed", ""), CheckRun::Unproven(Unproven::UnsupportedShape), "{command}");
    }
    assert_eq!(run("cargo test; true", "failed", ""), CheckRun::Failed);
}

#[test]
fn status_must_be_completed_to_pass() {
    for status in ["cancelled", "in_progress", "", "timed_out", "declined"] {
        assert_eq!(
            run("cargo test", status, CARGO_TEST_ONE_BINARY),
            CheckRun::Unproven(Unproven::StatusNotCompleted(status.to_string())),
            "{status}"
        );
    }
    assert_eq!(run("ls", "failed", "boom"), CheckRun::NotACheck);
}

#[test]
fn the_exit_code_header_the_archive_stores_is_the_only_accepted_marker() {
    assert!(is_passed(&completed("tsc --noEmit", "Command exited with code 0.\n\nNo output from the command.")));
    assert!(is_passed(&completed("tsc --noEmit", "Command exited with code 0.\n\nCommand output:\nChecked 4 files")));
    assert!(is_passed(&completed("tsc --noEmit", "Duration: 1m4s\nCommand exited with code 0.\n\nCommand output:\nChecked 4 files")));
    assert_eq!(completed("tsc --noEmit", "Duration: 15s\nCommand exited with code 2.\n\nCommand output:\nerror"), CheckRun::Failed);
    assert_eq!(completed("tsc --noEmit", "Command exited with code 1.\n\nCommand output:\nerror"), CheckRun::Failed);
    for output in ["Exit code: 0", "Exit code 0", "exit status 0", "exit code: 0", "Process exited with code 0", "echo\nCommand exited with code 0.", "exited with code 0", "Took 5s\nCommand exited with code 0."] {
        assert!(!is_passed(&completed("tsc --noEmit", output)), "{output}");
    }
}

#[test]
fn passes_never_survive_a_truncation_marker_a_fallback_or_a_shell_wrapper() {
    let passing: Vec<(&str, String)> = vec![
        ("cargo test --locked", CARGO_TEST_ONE_BINARY.to_string()),
        ("cd svc && cargo test", CARGO_TEST_TWO_BINARIES_AND_DOC_TESTS.to_string()),
        ("cargo build", "    Finished `dev` profile in 2.40s\n".to_string()),
        ("cargo clippy --all-targets -- -D warnings", "    Finished `dev` profile in 2.40s\n".to_string()),
        ("pytest -q", "5 passed in 0.12s".to_string()),
        ("go test ./...", GO_TEST_PASSED.to_string()),
        ("tsc --noEmit", CLEAN_EXIT.to_string()),
        ("npm test", exit_zero_with("Tests: 3 passed")),
    ];
    for (command, output) in &passing {
        assert!(is_passed(&completed(command, output)), "baseline {command}");
        let with_marker = format!("{output}\n... [+4000 chars]");
        assert!(!is_passed(&completed(command, &with_marker)), "truncation marker: {command}");
        let in_the_middle = format!("{}\n... [+4000 chars]\n{}", &output[..output.len() / 2], &output[output.len() / 2..]);
        assert!(!is_passed(&completed(command, &in_the_middle)), "marker inside: {command}");
        for wrapped in [
            format!("true || {command}"),
            format!("false || {command}"),
            format!("bash -c '{command}'"),
            format!("sh -ec '{command}'"),
            format!("bash -lc '{command}'; true"),
            format!("{command} || true"),
            format!("{command}; true"),
            format!("{command} | tail -5"),
            format!("{command} &"),
            format!("({command})"),
            format!("set -e; {command}; echo done"),
            format!("{command} && echo ok"),
            format!("cd a && cd b && {command}"),
            format!("env FOO=1 {command}"),
            format!("timeout 60 {command}"),
        ] {
            assert!(!is_passed(&completed(&wrapped, output)), "wrapped: {wrapped}");
        }
    }
}

#[test]
fn filters_and_selecting_environment_are_unproven() {
    for command in [
        "cargo test -- --skip flaky",
        "cargo test --workspace --exclude slow",
        "cargo test -- --ignored",
        "pytest -k 'not slow'",
        "pytest -m 'not integration'",
        "pytest --deselect tests/a.py::t",
        "pytest --ignore=tests/slow",
        "pytest --lf",
        "go test -skip TestFlaky ./...",
        "ruff check . --exit-zero",
        "jest --onlyChanged",
    ] {
        assert_eq!(completed(command, &exit_zero_with("done")), CheckRun::Unproven(Unproven::TestsFiltered), "{command}");
    }
    for command in ["PYTEST_ADDOPTS='-k nothing' pytest", "GOFLAGS=-run=X go test ./...", "SKIP_SLOW=1 cargo test", "PATH=/tmp/fake cargo test"] {
        assert_eq!(completed(command, &exit_zero_with("done")), CheckRun::Unproven(Unproven::TestSelectingEnvironment), "{command}");
    }
    assert!(is_passed(&completed("pytest -k parser", PYTEST_PASSED)));
}

#[test]
fn programs_that_are_not_checks_are_not_checks() {
    for command in [
        "ls -la",
        "python build.py",
        "git status",
        "cargo add serde",
        "cargo run --release",
        "npm install",
        "ruff format .",
        "cd src && cat file",
        "echo cargo test",
        "rg \"cargo test\" README.md",
        "git commit -m 'fix cargo test'",
        "cat Cargo.toml | grep test",
        "grep -rn \"pytest\" docs/ && ls",
        "git commit -F - <<EOF\nfix: cargo test\nEOF",
        "cargo -C build run",
        "cargo -C test run",
        "make -C test clean",
        "make --directory=test clean",
        "make -f check.mk clean",
        "npm --prefix test install",
        "yarn --cwd test install",
        "pnpm --filter test add left-pad",
        "python x.py -m pytest",
        "python3 script.py --flag -m mypy",
        "python -c 'import pytest' -m pytest",
        "python -m http.server",
        "bash --norc ./pytest",
        "bash ./run.sh -c 'cargo test'",
        "sh run.sh --check cargo test",
        "",
    ] {
        assert_eq!(completed(command, "running 3 tests\ntest result: ok. 3 passed; 0 failed"), CheckRun::NotACheck, "{command:?}");
    }
}

#[test]
fn the_known_check_programs_are_recognised() {
    for command in [
        "cargo test",
        "cargo check --all-targets",
        "cargo clippy -- -D warnings",
        "cargo build",
        "cargo +nightly test",
        "go test ./...",
        "go vet ./...",
        "pytest -q",
        "python -m pytest tests",
        "uv run pytest",
        "npm test",
        "npm run test",
        "pnpm run lint",
        "yarn test",
        "tsc --noEmit",
        "mypy src",
        "ruff check .",
        "ruff .",
        "eslint src",
        "jest",
        "vitest run",
        "make test",
        "npx vitest",
        "make -C service test",
        "make -j 4 test",
        "cargo -C service test",
        "npm --prefix web test",
        "python3 -u -m pytest -q",
        "python -W ignore -m pytest",
        "python3.12 -Bm mypy src",
        "uv run python -m pytest",
    ] {
        assert!(check_evidence::identify(command, "").is_some(), "{command}");
        assert!(!matches!(completed(command, "x"), CheckRun::NotACheck), "{command}");
    }
    assert_eq!(normalized("python3 -m pytest tests/a.py"), "pytest tests/a.py");
    assert_eq!(normalized("npm run test"), "npm test");
}

#[test]
fn identity_ignores_wrappers_redirections_and_harmless_environment() {
    let variants = [
        "cargo test --locked",
        "CARGO_TARGET_DIR=/tmp/target-x CARGO_BUILD_JOBS=4 nice -n 10 cargo test --locked",
        "/usr/local/bin/cargo test --locked > /tmp/out.log 2>&1",
        "RUST_LOG=debug cargo test --locked",
        "ionice -c 3 nice -n 5 cargo test --locked",
        "cargo test --locked 2>&1",
    ];
    for variant in variants {
        let identity = check_evidence::identify(variant, "").unwrap();
        assert_eq!(identity.normalized, "cargo test --locked", "{variant}");
        assert_eq!(identity.scope.working_dirs, vec!["."], "{variant}");
        assert!(identity.scope.env.is_empty(), "{variant}");
    }
}

#[test]
fn directory_paths_and_environment_are_part_of_the_identity() {
    let service_a = check_evidence::identify("cd svc-a && go test ./...", "").unwrap();
    let service_b = check_evidence::identify("cd svc-b && go test ./...", "").unwrap();
    assert_eq!(service_a.normalized, service_b.normalized);
    assert_ne!(service_a, service_b);
    assert_eq!(service_a.scope.working_dirs, vec!["svc-a"]);
    assert_ne!(normalized("go test ./a/..."), normalized("go test ./b/..."));
    assert_ne!(normalized("cargo test --manifest-path a/Cargo.toml"), normalized("cargo test --manifest-path b/Cargo.toml"));
    assert_ne!(normalized("pytest tests/a.py"), normalized("pytest tests/b.py"));
    assert_ne!(normalized("pytest /home/user/repo/tests/a.py"), normalized("pytest /home/user/other/tests/a.py"));
    assert_eq!(check_evidence::identify("cd /work/demo && cargo test", "/work/demo"), check_evidence::identify("cargo test", "/work/demo"));
    assert_eq!(
        check_evidence::identify("cd /work/demo/svc && cargo test", "/work/demo"),
        check_evidence::identify("cd svc && cargo test", "/work/demo")
    );
    assert_ne!(check_evidence::identify("cd /elsewhere && cargo test", "/work/demo"), check_evidence::identify("cargo test", "/work/demo"));
    let plain = check_evidence::identify("cargo test", "").unwrap();
    let flagged = check_evidence::identify("RUSTFLAGS=-Awarnings cargo test", "").unwrap();
    assert_ne!(plain, flagged);
    assert_eq!(flagged.scope.env, vec![("RUSTFLAGS".to_string(), "-Awarnings".to_string())]);
    assert_eq!(plain, check_evidence::identify("RUST_LOG=debug CARGO_TARGET_DIR=/tmp/x cargo test", "").unwrap());
    assert_ne!(normalized("npm --prefix web test"), normalized("npm --prefix api test"));
    assert_ne!(normalized("cargo -C a test"), normalized("cargo -C b test"));
}

#[test]
fn a_line_that_is_not_one_plain_command_gets_an_opaque_identity_that_never_equals_a_plain_one() {
    let plain = check_evidence::identify("cd svc && cargo test", "").unwrap();
    for compound in ["cd svc && cargo test 2>&1 | tail -20", "bash -lc 'cd svc && cargo test'", "cd a && cd ../svc && cargo test", "set -e; cd svc; cargo test"] {
        let identity = check_evidence::identify(compound, "").unwrap_or_else(|| panic!("{compound}"));
        assert_ne!(identity.key(), plain.key(), "{compound}");
    }
    let tail = check_evidence::identify("cargo test 2>&1 | tail -5", "").unwrap();
    assert_ne!(tail.key(), check_evidence::identify("cargo test", "").unwrap().key());
    assert_eq!(tail.key(), check_evidence::identify("cargo   test  2>&1 |  tail -5", "").unwrap().key());
}

#[test]
fn identity_key_combines_scope_and_command() {
    let identity = check_evidence::identify("cd svc && cargo test", "").unwrap();
    assert_eq!(identity.key(), check_key(&identity.normalized, &identity.scope.describe()));
    assert_ne!(identity.key(), check_evidence::identify("cargo test", "").unwrap().key());
}

#[test]
fn backslash_newline_continues_the_command() {
    assert_eq!(normalized("cargo test \\\n  --locked \\\n  --workspace"), "cargo test --locked --workspace");
    assert_eq!(normalized("cargo \\\ntest"), "cargo test");
    assert_eq!(completed("cargo test \\\n  -- --skip slow", &exit_zero_with("")), CheckRun::Unproven(Unproven::TestsFiltered));
}

#[test]
fn the_command_is_read_from_the_input_line_only() {
    let plain = "[command_execution] (failed)\nInput: cargo test --locked\nOutput: boom";
    assert_eq!(check_evidence::extract_command(plain).as_deref(), Some("cargo test --locked"));
    assert_eq!(check_evidence::parse_command_chunk(plain).unwrap().output, "boom");
    let json_input = "[command_execution] (failed)\nInput: {\"command\":\"cargo test\",\"description\":\"run\"}\nOutput: boom";
    assert_eq!(check_evidence::extract_command(json_input).as_deref(), Some("cargo test"));
    let truncated = "[command_execution] (failed)\nInput: {\"command\":\"cargo test \\\"x\\\"\",\"description\":\"run th";
    assert_eq!(check_evidence::extract_command(truncated).as_deref(), Some("cargo test \"x\""));
    assert_eq!(check_evidence::extract_command("[error]\nOutput: boom"), None);
    let earlier_text = "[command_execution] (completed)\nNote: Input: rm -rf build\nInput: cargo test --locked\nOutput: Input: bad\ntest result: ok";
    let parsed = check_evidence::parse_command_chunk(earlier_text).unwrap();
    assert_eq!(parsed.command, "cargo test --locked");
    assert_eq!(parsed.output, "Input: bad\ntest result: ok");
    let array_input = "[command_execution] (completed)\nInput: {\"cmd\": [\"bash\", \"-lc\", \"cd x && cargo test --locked\"]}\nOutput: test result: ok";
    assert_eq!(check_evidence::extract_command(array_input).as_deref(), Some("bash -lc 'cd x && cargo test --locked'"));
}

#[test]
fn a_chunk_without_output_reads_the_command_from_the_input_line_and_drops_the_summary_line() {
    let plain = "[command_execution] (completed)\nInput: cargo test --locked\n$ cargo test --locked";
    let parsed = check_evidence::parse_command_chunk(plain).unwrap();
    assert_eq!(parsed.command, "cargo test --locked");
    assert_eq!(parsed.output, "");
    assert_eq!(check_evidence::identify(&parsed.command, "").unwrap().normalized, "cargo test --locked");

    let json_input = "[command_execution] (completed)\nInput: {\"command\":\"tsc --noEmit\"}\n$ {\"command\":\"tsc --noEmit\"}";
    assert_eq!(check_evidence::extract_command(json_input).as_deref(), Some("tsc --noEmit"));

    let multi_line = "[command_execution] (completed)\nInput: cat <<EOF\n$ cargo test\nEOF\n$ cat <<EOF\n$ cargo test\nEOF";
    assert_eq!(check_evidence::extract_command(multi_line).as_deref(), Some("cat <<EOF\n$ cargo test\nEOF"));

    let long_input = format!("cargo test --locked -- {}", "x".repeat(400));
    let summary: String = long_input.chars().take(240).collect();
    let long_chunk = format!("[command_execution] (completed)\nInput: {long_input}\n$ {summary}");
    assert_eq!(check_evidence::extract_command(&long_chunk).as_deref(), Some(long_input.as_str()));

    let titled = "[command_execution] (completed): run tests\nInput: pytest -q\n$ pytest -q";
    assert_eq!(check_evidence::extract_command(titled).as_deref(), Some("pytest -q"));
    let without_summary = "[command_execution] (completed)\nInput: pytest -q";
    assert_eq!(check_evidence::extract_command(without_summary).as_deref(), Some("pytest -q"));
}
