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

const ALL_IGNORED: &str = "running 3 tests\ntest a ... ignored\n\ntest result: ok. 0 passed; 0 failed; 3 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";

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
    let npm_passed = exit_zero_with("Tests: 3 passed");
    let empty_ok = exit_zero_with("");
    let up_to_date = exit_zero_with("all targets are up to date");
    let vitest_passed = exit_zero_with(" Test Files  1 passed (1)\n");
    let all_pass: &str = "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s";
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
        ("tsc --version>/dev/null", CLEAN_EXIT, "attached redirect hides --version"),
        ("eslint --help>/dev/null", CLEAN_EXIT, "attached redirect hides --help"),
        ("jest --listTests>/dev/null", CLEAN_EXIT, "attached redirect hides --listTests"),
        ("ruff check . --exit-zero>/dev/null", CLEAN_EXIT, "attached redirect hides --exit-zero"),
        ("cargo test -- --ignored>&2", all_pass, "attached redirect hides --ignored"),
        ("pytest --lf>&2", PYTEST_PASSED, "attached redirect hides --lf"),
        ("cargo clippy -- -D warnings>&2", "warning: unused import\n    Finished `dev` profile in 1.0s\n", "attached redirect with a warning"),
        ("cargo test 2>/dev/null", CARGO_TEST_ONE_BINARY, "stderr sent to /dev/null"),
        ("cargo test 2>&-", CARGO_TEST_ONE_BINARY, "stderr closed"),
        ("cargo test > /dev/null 2>&1", CARGO_TEST_ONE_BINARY, "all output discarded"),
        ("cargo test 2>&1 >file", CARGO_TEST_ONE_BINARY, "stdout to a file"),
        ("cargo test --locked 2>&1", CARGO_TEST_ONE_BINARY, "any redirect"),
        ("cd /work/demo && cargo test --locked > build.log 2>&1", CARGO_TEST_ONE_BINARY, "redirect to a log"),
        ("cargo test", ALL_IGNORED, "every test ignored"),
        ("cargo test --doc", ALL_IGNORED, "doc tests all ignored"),
        ("cargo test", "test result: ok. 3 passed; 0 failed", "result without a header"),
        ("cargo test", "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured\nrunning 3 tests", "result before its header"),
        ("cargo test", "running 3 tests\nrunning 4 tests\ntest result: ok. 3 passed; 0 failed\ntest result: ok. 4 passed; 0 failed", "two headers then two results"),
        ("cargo test", "running 3 tests\ntest result: ok. 3 passed; 0 failed\ntest result: ok. 3 passed; 0 failed", "one header for two results"),
        ("cargo build", "\x1b[1m\x1b[31merror\x1b[0m: could not compile `x`\n    Finished `dev` profile", "ansi coloured error"),
        ("cargo clippy -- -D warnings", "\x1b[33mwarning\x1b[0m: unused import\n    Finished `dev` profile", "ansi coloured warning"),
        ("cargo test", "running 1 test\ntest a ... \x1b[31mFAILED\x1b[0m\n\ntest result: ok. 1 passed; 0 failed", "ansi coloured FAILED"),
        ("pytest", "\x1b[31mERROR\x1b[0m collecting tests/a.py\n===== 5 passed in 0.12s =====", "ansi coloured ERROR"),
        ("python3 -c\"import pytest\" -m pytest", PYTEST_PASSED, "python -c with an attached quote"),
        ("python3 -cpass -m mypy", CLEAN_EXIT, "python -c with an attached program"),
        ("cargo test -- --ig\\\nnored", all_pass, "backslash newline splits a flag"),
        ("pytest --l\\\nf", PYTEST_PASSED, "backslash newline splits a pytest flag"),
        ("cargo test --locked \\\n  --workspace", CARGO_TEST_ONE_BINARY, "backslash continuation"),
        ("cargo test --locked ... [+300 chars]", CARGO_TEST_ONE_BINARY, "truncated command"),
        ("tsc --noEmit", "Command exited with code 0. (subprocess ok...)\n\nCommand output:\nChecked", "exit header with a suffix"),
        ("tsc --noEmit", "Command exited with code 0.5\n\nCommand output:\nChecked", "exit header with a fraction"),
        ("tsc --noEmit", "Command exited with code 0.\nsrc/a.ts(1,1): note", "exit header without the blank line"),
        ("tsc --noEmit", "Command exited with code 0.\n\nCommand output: extra\n", "exit header with text after the label"),
        ("tsc --noEmit", "Command exited with code 99999999999999999999.\n\nNo output from the command.", "exit code too large to parse"),
        ("go test ./...", "ok starting test", "log line that starts with ok"),
        ("go test ./...", "ok  \texample.com/demo/a\t0.012s\nok  \texample.com/demo/b\n?   \texample.com/demo/c\t[no test files]", "incomplete ok line before a no-test-files line"),
        ("go test ./...", "=== RUN   TestA\n--- PASS: TestA (0.00s)\nPASS\nok  \texample.com/demo\t0.1s", "verbose lines without -v"),
        ("go test -v ./...", "ok  \texample.com/demo/a\t0.1s\n=== RUN   TestB\n--- PASS: TestB (0.00s)\nPASS", "verbose run cut before its ok line"),
        ("go test -run TestA ./...", GO_TEST_PASSED, "go test -run"),
        ("go test -exec true ./...", GO_TEST_PASSED, "go test -exec true"),
        ("go test -short ./...", GO_TEST_PASSED, "go test -short"),
        ("go test -skip TestA ./...", GO_TEST_PASSED, "go test -skip"),
        ("ruff --exit-zero check .", CLEAN_EXIT, "ruff exit-zero before the subcommand"),
        ("ruff check -e .", CLEAN_EXIT, "ruff -e"),
        ("ruff check --exit-zero .", CLEAN_EXIT, "ruff check exit-zero"),
        ("ruff format .", CLEAN_EXIT, "ruff format rewrites files"),
        ("cargo nextest run", CARGO_TEST_ONE_BINARY, "nextest run"),
        ("cargo nextest run --no-tests=pass", CARGO_TEST_ONE_BINARY, "nextest no tests pass"),
        ("cargo nextest run --workspace", CARGO_TEST_ONE_BINARY, "nextest workspace"),
        ("cargo nextest list", CARGO_TEST_ONE_BINARY, "nextest list"),
        ("make -n test", "ok", "make dry run"),
        ("make -i test", "ok", "make ignoring errors"),
        ("mvn -DskipTests test", CLEAN_EXIT, "maven skipping tests"),
        ("gradle -x test build", CLEAN_EXIT, "gradle excluding the test task"),
        ("vitest list", CLEAN_EXIT, "vitest list"),
        ("tsc --showConfig", CLEAN_EXIT, "tsc showConfig"),
        ("tsc --noEmit --listFiles", CLEAN_EXIT, "tsc extra flag"),
        ("tsc -p tsconfig.json --noEmit", CLEAN_EXIT, "tsc flags in another order"),
        ("ninja -C test clean", CLEAN_EXIT, "ninja clean in a test directory"),
        ("just -f test clean", CLEAN_EXIT, "just clean with a test file"),
        ("pytest -o addopts=-k", PYTEST_PASSED, "pytest override of addopts"),
        ("pytest -p xdist", PYTEST_PASSED, "pytest plugin"),
        ("pytest tests/a.py::test_one", PYTEST_PASSED, "pytest node id"),
        ("python3 -u -m pytest", PYTEST_PASSED, "python with an extra flag"),
        ("uv run pytest", PYTEST_PASSED, "runner prefix"),
        ("/tmp/fake/cargo test", CARGO_TEST_ONE_BINARY, "cargo from a path"),
        ("cargo +nightly test", CARGO_TEST_ONE_BINARY, "toolchain override"),
        ("cargo test --locked some_test", CARGO_TEST_ONE_BINARY, "test name filter"),
        ("cargo test --doc", CARGO_TEST_ONE_BINARY, "doc tests only"),
        ("cargo test --examples", CARGO_TEST_ONE_BINARY, "examples only"),
        ("cargo test --benches", CARGO_TEST_ONE_BINARY, "benches only"),
        ("cargo test -- --test-threads=1", CARGO_TEST_ONE_BINARY, "harness arguments"),
        ("cargo test --config build.rustflags=[]", CARGO_TEST_ONE_BINARY, "cargo config override"),
        ("cargo clippy -- -A warnings", "    Finished `dev` profile\n", "clippy allowing warnings"),
        ("cargo clippy -- -D warnings -A clippy::all", "    Finished `dev` profile\n", "clippy with an extra allow"),
        ("cargo fmt", CLEAN_EXIT, "cargo fmt rewrites files"),
        ("cargo fmt --check -- --config x=y", CLEAN_EXIT, "cargo fmt extra arguments"),
        ("mypy --ignore-missing-imports src", CLEAN_EXIT, "mypy extra flag"),
        ("MAKEFLAGS=-n make test", "ok", "make flags through the environment"),
        ("RUSTFLAGS=--cap-lints=allow cargo clippy", "    Finished `dev` profile\n", "rustflags environment"),
        ("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=true cargo test", CARGO_TEST_ONE_BINARY, "target runner environment"),
        ("CARGO_TARGET_X86_64_APPLE_DARWIN_RUNNER=true cargo test", CARGO_TEST_ONE_BINARY, "environment outside the allowlist"),
        ("GOENV=/tmp/x go test ./...", GO_TEST_PASSED, "go environment file"),
        ("RUST_LOG=a b cargo test", CARGO_TEST_ONE_BINARY, "environment value with a space"),
        ("RUST_LOG=$X cargo test", CARGO_TEST_ONE_BINARY, "environment value with a variable"),
        ("cd ~- && cargo test", CARGO_TEST_ONE_BINARY, "cd to the previous directory"),
        ("cd '' && cargo test", CARGO_TEST_ONE_BINARY, "cd to an empty quoted path"),
        ("cd ~ && cargo test", CARGO_TEST_ONE_BINARY, "cd to home"),
        ("cd /work/demo && cargo test", CARGO_TEST_ONE_BINARY, "cd to an absolute path"),
        ("cd -x && cargo test", CARGO_TEST_ONE_BINARY, "cd with a flag"),
        ("cd a && cd b && cargo test", CARGO_TEST_ONE_BINARY, "two cd steps"),
        ("cargo test && cd a", CARGO_TEST_ONE_BINARY, "cd after the check"),
        ("nice -n x cargo test", CARGO_TEST_ONE_BINARY, "nice with a bad level"),
        ("nice -n 10 -n 5 cargo test", CARGO_TEST_ONE_BINARY, "nice repeated flag"),
        ("ionice -c 3 -x 1 cargo test", CARGO_TEST_ONE_BINARY, "ionice with another flag"),
        ("npm test", &npm_passed, "npm is not a listed tool"),
        ("npm run lint", &empty_ok, "npm script is not a listed tool"),
        ("eslint .", CLEAN_EXIT, "eslint is not a listed tool"),
        ("go vet ./...", CLEAN_EXIT, "go vet is not a listed tool"),
        ("go build ./...", CLEAN_EXIT, "go build is not a listed tool"),
        ("make test", &up_to_date, "make is not a listed tool"),
        ("shellcheck run.sh", CLEAN_EXIT, "shellcheck is not a listed tool"),
        ("vitest run", &vitest_passed, "vitest is not a listed tool"),
        ("pytest -k parser", PYTEST_PASSED, "keyword selection"),
    ];
    let passed: Vec<String> = cases
        .iter()
        .filter_map(|(command, output, why)| {
            let verdict = completed(command, output);
            is_passed(&verdict).then(|| format!("{why}: {command:?}"))
        })
        .collect();
    assert!(passed.is_empty(), "{} false passes: {passed:#?}", passed.len());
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
    ] {
        assert_eq!(completed(command, "running 3 tests\ntest result: ok. 3 passed; 0 failed"), CheckRun::NotACheck, "{command}");
    }
    assert_eq!(
        completed("cargo test --no-run && cargo test --list", "running 3 tests\ntest result: ok. 3 passed; 0 failed"),
        CheckRun::Unproven(Unproven::UnsupportedShape)
    );
}

#[test]
fn true_passes_stay_passed() {
    let cases: Vec<(&str, String)> = vec![
        ("cargo test", CARGO_TEST_ONE_BINARY.to_string()),
        ("cargo test --locked", CARGO_TEST_ONE_BINARY.to_string()),
        ("cargo test --locked --features server", CARGO_TEST_TWO_BINARIES_AND_DOC_TESTS.to_string()),
        ("cargo test --locked --features=server -p demo --test api", CARGO_TEST_ONE_BINARY.to_string()),
        ("cargo test", "running 3 tests\ntest result: ok. 3 passed; 0 failed".to_string()),
        ("cargo test", "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out".to_string()),
        ("cargo test", CARGO_TEST_ONE_BINARY.replace('\n', "\r\n")),
        ("cargo test", format!("\x1b[32m{}\x1b[0m", CARGO_TEST_ONE_BINARY.replace("ok.", "\x1b[32mok\x1b[0m."))),
        ("cd svc && cargo test", CARGO_TEST_ONE_BINARY.to_string()),
        ("RUST_LOG=1 cargo test", CARGO_TEST_ONE_BINARY.to_string()),
        ("CARGO_TARGET_DIR=/tmp/target CARGO_INCREMENTAL=0 nice -n 10 cargo test --locked", CARGO_TEST_ONE_BINARY.to_string()),
        ("CARGO_BUILD_JOBS=4 nice -n 10 cargo test --locked", CARGO_TEST_ONE_BINARY.to_string()),
        ("ionice -c 3 -n 7 nice cargo test --locked", CARGO_TEST_ONE_BINARY.to_string()),
        ("cargo test", exit_zero_with(CARGO_TEST_ONE_BINARY)),
        ("cargo build", "   Compiling demo v0.1.0\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 2.40s\n".to_string()),
        ("cargo check --all-targets", "    Checking demo v0.1.0\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.90s\n".to_string()),
        ("cargo clippy --all-targets -- -D warnings", "    Checking demo v0.1.0\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.10s\n".to_string()),
        ("cargo clippy -- -D warnings -D clippy::pedantic", "    Finished `dev` profile in 1.10s\n".to_string()),
        ("cargo clippy", "warning: unused variable\n  --> src/a.rs:1:1\n\n    Finished `dev` profile in 1.0s\n".to_string()),
        ("pytest", PYTEST_PASSED.to_string()),
        ("pytest -q", "..... [100%]\n5 passed in 0.12s\n".to_string()),
        ("pytest -q -x -ra --tb=short -p no:cacheprovider tests/a.py tests", "5 passed in 0.12s".to_string()),
        ("pytest", "===== 5 passed, 1 skipped, 2 warnings in 0.12s =====".to_string()),
        ("python3 -m pytest tests", "===== 5 passed in 1.12s (0:00:01) =====".to_string()),
        ("python -m pytest", "5 passed in 0.12s".to_string()),
        ("go test ./...", GO_TEST_PASSED.to_string()),
        ("go test -race -count=1 -cover ./a/... ./b", "ok  \texample.com/demo\t0.5s\tcoverage: 80.0% of statements\n".to_string()),
        ("go test -v ./...", "=== RUN   TestA\n--- PASS: TestA (0.00s)\nPASS\nok  \texample.com/demo\t0.5s\n".to_string()),
        ("cd svc && go test ./...", "ok  \texample.com/demo\t0.5s\n".to_string()),
        ("tsc --noEmit", CLEAN_EXIT.to_string()),
        ("tsc --noEmit -p tsconfig.app.json", CLEAN_EXIT.to_string()),
        ("tsc --noEmit", "Duration: 1m4s\r\nCommand exited with code 0.\r\n\r\nCommand output:\r\nChecked 4 files".to_string()),
        ("mypy src tests", CLEAN_EXIT.to_string()),
        ("mypy --strict --config-file mypy.ini src", CLEAN_EXIT.to_string()),
        ("ruff check .", CLEAN_EXIT.to_string()),
        ("ruff check", CLEAN_EXIT.to_string()),
        ("ruff format --check src", CLEAN_EXIT.to_string()),
        ("cargo fmt --check", CLEAN_EXIT.to_string()),
        ("cargo fmt --all --check", CLEAN_EXIT.to_string()),
    ];
    for (command, output) in &cases {
        let verdict = completed(command, output);
        assert!(is_passed(&verdict), "{command:?} => {verdict:?}");
    }
}

#[test]
fn a_passed_check_reports_its_directory() {
    let verdict = completed("cd svc && RUST_LOG=1 cargo test --locked", CARGO_TEST_ONE_BINARY);
    let identity = verdict.identity().expect("passed");
    assert_eq!(identity.normalized, "cargo test --locked");
    assert_eq!(identity.scope.working_dirs, vec!["svc"]);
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
        ("tsc --noEmit", "completed", "a.ts(1,1): error TS1005: ';' expected."),
        ("tsc --noEmit", "failed", "Command exited with code 2.\n\nCommand output:\na.ts(1,1): error TS1005"),
        ("pytest", "completed", "== 2 failed, 5 passed in 0.3s =="),
        ("pytest", "completed", "ERROR collecting tests/test_a.py\n== 1 error in 0.1s =="),
        ("pytest", "completed", "7 passed\nExit code 1"),
        ("go test ./...", "completed", "--- FAIL: TestX\nFAIL\texample.com/pkg\t0.1s"),
        ("go test ./...", "completed", "panic: runtime error: index out of range"),
        ("mypy .", "completed", "a.py:3: error: bad"),
        ("cargo build", "completed", "\x1b[31merror\x1b[0m[E0432]: unresolved import"),
        ("cargo test", "completed", "Command exited with code 101.\r\n\r\nCommand output:\r\nrunning 1 test"),
        ("cargo test", "completed", "Command exited with code 99999999999999999999.\n\nNo output from the command."),
    ];
    for (command, status, output) in failed_cases {
        assert_eq!(run(command, status, output), CheckRun::Failed, "{command} [{status}] {output}");
    }
}

#[test]
fn a_line_that_is_not_one_plain_check_is_never_reported_as_a_failed_check() {
    for (command, status, output) in [
        ("cargo test || true", "completed", "running 1 test\ntest a ... FAILED"),
        ("cd svc && cargo test 2>&1 | tail -20", "completed", "test result: FAILED. 0 passed; 1 failed"),
        ("echo start; cargo test", "failed", "Command exited with code 1.\n\nNo output from the command."),
        ("echo \"a && b\"; cargo fmt --check", "failed", "Command exited with code 1.\n\nNo output from the command."),
        ("git checkout missing-branch && cargo test", "failed", "Command exited with code 1.\n\nNo output from the command."),
        ("cat <<'EOF'\ncargo test\nEOF", "failed", "Command exited with code 1.\n\nNo output from the command."),
        ("tsc", "completed", "a.ts(1,1): error TS1005: ';' expected."),
        ("tsc", "failed", "Command exited with code 2.\n\nCommand output:\na.ts(1,1): error TS1005"),
    ] {
        assert_eq!(run(command, status, output), CheckRun::Unproven(Unproven::UnsupportedShape), "{command}");
    }
    for (command, status, output) in [
        ("bash -c 'cargo test'", "failed", "boom"),
        ("echo bash -c 'cargo test'", "failed", "Command exited with code 1.\n\nNo output from the command."),
        ("MSG=\"\\\" cargo test\" false", "failed", "Command exited with code 1.\n\nNo output from the command."),
        ("bash -c 'echo '\\''hi'\\'' && cargo test'", "failed", "test result: FAILED. 1 passed; 1 failed"),
    ] {
        assert_eq!(run(command, status, output), CheckRun::NotACheck, "{command}");
    }
}

#[test]
fn a_check_that_may_never_have_run_is_not_failed_by_the_status_alone() {
    for command in ["true || cargo test", "cargo build || cargo test"] {
        assert_eq!(run(command, "failed", ""), CheckRun::Unproven(Unproven::UnsupportedShape), "{command}");
    }
    assert_eq!(run("[ -f marker ] || bash -c 'cargo test'", "failed", ""), CheckRun::NotACheck);
    assert_eq!(run("cargo test; true", "failed", ""), CheckRun::Unproven(Unproven::UnsupportedShape));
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
    assert!(is_passed(&completed("tsc --noEmit", "Duration: 1m4s\r\nCommand exited with code 0.\r\n\r\nCommand output:\r\nChecked 4 files")));
    assert_eq!(completed("tsc --noEmit", "Duration: 15s\nCommand exited with code 2.\n\nCommand output:\nerror"), CheckRun::Failed);
    assert_eq!(completed("tsc --noEmit", "Command exited with code 1.\n\nCommand output:\nerror"), CheckRun::Failed);
    for output in [
        "Exit code: 0",
        "Exit code 0",
        "exit status 0",
        "exit code: 0",
        "Process exited with code 0",
        "echo\nCommand exited with code 0.",
        "exited with code 0",
        "Took 5s\nCommand exited with code 0.",
        "Command exited with code 0.",
        "Command exited with code 0.\n\nNo output from the command. and more",
        "Duration: soon\nCommand exited with code 0.\n\nNo output from the command.",
    ] {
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
        ("mypy src", exit_zero_with("Success: no issues found")),
    ];
    for (command, output) in &passing {
        assert!(is_passed(&completed(command, output)), "baseline {command}");
        let with_marker = format!("{output}\n... [+4000 chars]");
        assert!(!is_passed(&completed(command, &with_marker)), "truncation marker: {command}");
        let in_the_middle = format!("{}\n... [+4000 chars]\n{}", &output[..output.len() / 2], &output[output.len() / 2..]);
        assert!(!is_passed(&completed(command, &in_the_middle)), "marker inside: {command}");
        let ansi_failure = format!("{output}\n\x1b[1;31mFAILED\x1b[0m\n");
        assert!(!is_passed(&completed(command, &ansi_failure)), "ansi failure line: {command}");
        let cut_command = format!("{command} ... [+300 chars]");
        assert!(!is_passed(&completed(&cut_command, output)), "truncated command: {cut_command}");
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
            format!("{command}>/dev/null"),
            format!("{command} >/dev/null"),
            format!("{command} 2>/dev/null"),
            format!("{command} 2>&1"),
            format!("{command} > out.log 2>&1"),
            format!("{command} < /dev/null"),
            format!("FOO=1 {command}"),
            format!("RUSTFLAGS=--cap-lints=allow {command}"),
            format!("MAKEFLAGS=-n {command}"),
            format!("{command} \\\n"),
            format!("{command}\n"),
            format!("'{command}'"),
            format!("echo `{command}`"),
            format!("{command} $EXTRA"),
        ] {
            assert!(!is_passed(&completed(&wrapped, output)), "wrapped: {wrapped}");
        }
    }
}

#[test]
fn flags_and_environment_outside_the_allowlists_are_unproven() {
    for command in [
        "cargo test -- --skip flaky",
        "cargo test --workspace --exclude slow",
        "cargo test -- --ignored",
        "pytest -k 'not slow'",
        "pytest -k parser",
        "pytest -m 'not integration'",
        "pytest --deselect tests/a.py::t",
        "pytest --ignore=tests/slow",
        "pytest --lf",
        "go test -skip TestFlaky ./...",
        "ruff check . --exit-zero",
        "PYTEST_ADDOPTS='-k nothing' pytest",
        "GOFLAGS=-run=X go test ./...",
        "SKIP_SLOW=1 cargo test",
        "PATH=/tmp/fake cargo test",
        "cargo test slow_test",
        "cargo test --doc",
    ] {
        assert_eq!(completed(command, &exit_zero_with("done")), CheckRun::Unproven(Unproven::UnsupportedShape), "{command}");
    }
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
        "cd src && cat file",
        "rg \"cargo test\" README.md",
        "git commit -m 'fix cargo test'",
        "cat Cargo.toml | grep test",
        "grep -rn \"pytest\" docs/ && ls",
        "cargo -C build run",
        "cargo -C test run",
        "make -C test clean",
        "make --directory=test clean",
        "make -f check.mk clean",
        "npm --prefix test install",
        "yarn --cwd test install",
        "pnpm --filter test add left-pad",
        "python -m http.server",
        "bash ./run.sh -c 'cargo test'",
        "",
    ] {
        assert_eq!(completed(command, "running 3 tests\ntest result: ok. 3 passed; 0 failed"), CheckRun::NotACheck, "{command:?}");
    }
    for command in [
        "ruff format .",
        "echo cargo test",
        "git commit -F - <<EOF\nfix: cargo test\nEOF",
        "python x.py -m pytest",
        "python3 script.py --flag -m mypy",
        "python -c 'import pytest' -m pytest",
        "bash --norc ./pytest",
        "sh run.sh --check cargo test",
    ] {
        assert_eq!(
            completed(command, "running 3 tests\ntest result: ok. 3 passed; 0 failed"),
            CheckRun::Unproven(Unproven::UnsupportedShape),
            "{command:?}"
        );
    }
}

#[test]
fn the_known_check_programs_are_recognised() {
    for command in [
        "cargo test",
        "cargo check --all-targets",
        "cargo clippy -- -D warnings",
        "cargo build",
        "cargo fmt --check",
        "go test ./...",
        "pytest -q",
        "python -m pytest tests",
        "python3 -m pytest",
        "tsc --noEmit",
        "mypy src",
        "ruff check .",
        "ruff format --check .",
    ] {
        assert!(check_evidence::identify(command, "").is_some(), "{command}");
        assert!(!matches!(completed(command, "x"), CheckRun::NotACheck), "{command}");
    }
    assert_eq!(normalized("python3 -m pytest tests/a.py"), "pytest tests/a.py");
    assert_eq!(normalized("cargo clippy --all-targets -- -D warnings"), "cargo clippy --all-targets -- -D warnings");
    assert_eq!(normalized("pytest ./tests/a.py"), "pytest tests/a.py");
}

#[test]
fn identity_ignores_wrappers_and_allowed_environment() {
    let variants = [
        "cargo test --locked",
        "CARGO_TARGET_DIR=/tmp/target-x CARGO_INCREMENTAL=0 nice -n 10 cargo test --locked",
        "RUST_LOG=debug cargo test --locked",
        "ionice -c 3 nice -n 5 cargo test --locked",
        "cargo   test\t--locked",
    ];
    for variant in variants {
        let identity = check_evidence::identify(variant, "").unwrap();
        assert_eq!(identity.normalized, "cargo test --locked", "{variant}");
        assert_eq!(identity.scope.working_dirs, vec!["."], "{variant}");
    }
}

#[test]
fn directory_and_paths_are_part_of_the_identity() {
    let service_a = check_evidence::identify("cd svc-a && go test ./...", "").unwrap();
    let service_b = check_evidence::identify("cd svc-b && go test ./...", "").unwrap();
    assert_eq!(service_a.normalized, service_b.normalized);
    assert_ne!(service_a, service_b);
    assert_eq!(service_a.scope.working_dirs, vec!["svc-a"]);
    assert_ne!(normalized("go test ./a/..."), normalized("go test ./b/..."));
    assert_ne!(normalized("cargo test --manifest-path a/Cargo.toml"), normalized("cargo test --manifest-path b/Cargo.toml"));
    assert_ne!(normalized("pytest tests/a.py"), normalized("pytest tests/b.py"));
    assert_ne!(normalized("pytest /home/user/repo/tests/a.py"), normalized("pytest /home/user/other/tests/a.py"));
    assert_eq!(check_evidence::identify("pytest /work/demo/tests/a.py", "/work/demo"), check_evidence::identify("pytest tests/a.py", "/work/demo"));
    assert_eq!(check_evidence::identify("cd ./svc/ && cargo test", ""), check_evidence::identify("cd svc && cargo test", ""));
    assert_ne!(check_evidence::identify("cd svc/.. && cargo test", "").unwrap().key(), check_evidence::identify("cargo test", "").unwrap().key());
    let plain = check_evidence::identify("cargo test", "").unwrap();
    assert_eq!(plain, check_evidence::identify("RUST_LOG=debug CARGO_TARGET_DIR=/tmp/x cargo test", "").unwrap());
    for opaque in ["cd /work/demo && cargo test", "RUSTFLAGS=-Awarnings cargo test", "cargo test 2>&1"] {
        let identity = check_evidence::identify(opaque, "/work/demo").unwrap_or_else(|| panic!("{opaque}"));
        assert_ne!(identity, plain, "{opaque}");
        assert_ne!(identity.key(), plain.key(), "{opaque}");
    }
}

#[test]
fn a_line_that_is_not_one_plain_command_gets_an_opaque_identity_that_never_equals_a_plain_one() {
    let plain = check_evidence::identify("cd svc && cargo test", "").unwrap();
    for compound in ["cd svc && cargo test 2>&1 | tail -20", "cd a && cd ../svc && cargo test", "set -e; cd svc; cargo test"] {
        let identity = check_evidence::identify(compound, "").unwrap_or_else(|| panic!("{compound}"));
        assert_ne!(identity.key(), plain.key(), "{compound}");
    }
    let tail = check_evidence::identify("cargo test 2>&1 | tail -5", "").unwrap();
    assert_ne!(tail.key(), check_evidence::identify("cargo test", "").unwrap().key());
    assert_eq!(tail.key(), check_evidence::identify("cargo   test  2>&1 |  tail -5", "").unwrap().key());
}

#[test]
fn compound_and_plain_identity_keys_never_collide() {
    let pairs = [
        ("cargo test --locked", "cargo test --locked\n"),
        ("cargo test --locked", "cargo test\n--locked"),
        ("cargo test --locked", "cargo test\r--locked"),
        ("pytest -q", "pytest -q\n"),
        ("cargo check --workspace", "cargo check --workspace\n"),
    ];
    for (plain_command, compound_command) in pairs {
        let plain = check_evidence::identify(plain_command, "").unwrap();
        let compound = check_evidence::identify(compound_command, "").unwrap();
        assert_eq!(plain.normalized, compound.normalized, "{compound_command:?}");
        assert_ne!(plain.key(), compound.key(), "{compound_command:?}");
        assert!(plain.key().starts_with("plain:"), "{}", plain.key());
        assert!(compound.key().starts_with("compound:"), "{}", compound.key());
    }
}

#[test]
fn the_default_scope_differs_from_an_explicit_current_directory() {
    let explicit = tabularium::check_evidence::CheckScope { working_dirs: vec![".".to_string()] };
    assert_ne!(tabularium::check_evidence::CheckScope::default().describe(), explicit.describe());
}

#[test]
fn identity_key_combines_scope_and_command() {
    let identity = check_evidence::identify("cd svc && cargo test", "").unwrap();
    assert_eq!(identity.key(), check_key(&identity.normalized, &identity.scope.describe()));
    assert_ne!(identity.key(), check_evidence::identify("cargo test", "").unwrap().key());
}

#[test]
fn a_backslash_makes_the_command_not_plain() {
    let continued = "cargo test \\\n  --locked \\\n  --workspace";
    assert_eq!(completed(continued, CARGO_TEST_ONE_BINARY), CheckRun::Unproven(Unproven::UnsupportedShape));
    assert!(check_evidence::identify(continued, "").unwrap().key().starts_with("compound:"));
    assert_eq!(completed("cargo test \\\n  -- --skip slow", &exit_zero_with("")), CheckRun::Unproven(Unproven::UnsupportedShape));
}

#[test]
fn the_command_is_read_from_the_input_line_only() {
    let plain = "[command_execution] (failed)\nInput: cargo test --locked\nOutput: boom";
    assert_eq!(check_evidence::extract_command(plain).as_deref(), Some("cargo test --locked"));
    assert_eq!(check_evidence::parse_command_chunk(plain).unwrap().output, "boom");
    let json_input = "[command_execution] (failed)\nInput: {\"command\":\"cargo test\",\"description\":\"run\"}\nOutput: boom";
    assert_eq!(check_evidence::extract_command(json_input).as_deref(), Some("cargo test"));
    let truncated = "[command_execution] (failed)\nInput: {\"command\":\"cargo test \\\"x\\\"\",\"description\":\"run th";
    assert_eq!(check_evidence::extract_command(truncated).as_deref(), Some("{\"command\":\"cargo test \\\"x\\\"\",\"description\":\"run th"));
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

#[test]
fn an_input_that_starts_with_a_brace_but_is_not_a_command_object_is_kept_as_text() {
    let shell_group = "[command_execution] (completed)\nInput: { cargo test; }\nOutput: boom";
    let parsed = check_evidence::parse_command_chunk(shell_group).unwrap();
    assert_eq!(parsed.command, "{ cargo test; }");
    assert_eq!(parsed.output, "boom");
    let other_object = "[command_execution] (completed)\nInput: {\"path\":\"a\"}\nOutput: boom";
    assert_eq!(check_evidence::extract_command(other_object).as_deref(), Some("{\"path\":\"a\"}"));
    assert_eq!(completed("{ cargo test; }", CARGO_TEST_ONE_BINARY), CheckRun::Unproven(Unproven::UnsupportedShape));
}

fn completed_in(command: &str, output: &str, workspace_root: &str) -> CheckRun {
    check_evidence::evaluate(&CommandRun { command, status: "completed", output, workspace_root })
}

const DEMO_ROOT: &str = "/work/demo";

fn assert_not_passed(verdict: &CheckRun, context: &str) {
    assert!(!is_passed(verdict), "{context}: {verdict:?}");
}

#[test]
fn an_unterminated_osc_cannot_swallow_the_failure_after_it() {
    let failing_cargo = "running 3 tests\ntest a ... FAILED\n\ntest result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n";
    let cases: Vec<(&str, String)> = vec![
        ("cargo test", format!("\x1b]0;title\n{failing_cargo}")),
        ("cargo test", format!("\x1b]8;;file:///a\u{9c}link\n{failing_cargo}")),
        ("tsc --noEmit", "Command exited with code 0.\n\nCommand output:\n\x1b]0;tsc\nsrc/a.ts(1,1): error TS2322: bad".to_string()),
    ];
    for (command, output) in &cases {
        assert_eq!(completed(command, output), CheckRun::Failed, "{command}: {output:?}");
    }
    let hidden_by_osc: Vec<(&str, String)> = vec![
        ("cargo test", format!("\x1b]0;title\n{CARGO_TEST_ONE_BINARY}")),
        ("cargo test", format!("{CARGO_TEST_ONE_BINARY}\x1b]0;title\n... [+400 chars]")),
        ("cargo clippy -- -D warnings", "\x1b]0;clippy\nwarning: unused import\n    Finished `dev` profile in 1.0s\n".to_string()),
        ("cargo test", format!("\x1b]0;a\nb\x07{CARGO_TEST_ONE_BINARY}")),
        ("cargo test", format!("\x1b]0;a\rb\x07{CARGO_TEST_ONE_BINARY}")),
        ("cargo test", format!("\u{9b}31m{CARGO_TEST_ONE_BINARY}")),
    ];
    for (command, output) in &hidden_by_osc {
        assert_not_passed(&completed(command, output), &format!("{command}: {output:?}"));
    }
}

#[test]
fn a_terminated_osc_is_still_stripped_from_a_true_pass() {
    for terminator in ["\x07", "\x1b\\", "\u{9c}"] {
        let output = format!("\x1b]0;title{terminator}\x1b]8;;file:///a{terminator}link\x1b]8;;{terminator}\n{CARGO_TEST_ONE_BINARY}");
        assert!(is_passed(&completed("cargo test", &output)), "terminator {terminator:?}");
    }
}

#[test]
fn a_working_directory_never_collides_with_an_absolute_path_argument() {
    let cases = [
        ("pytest", "tests/a.py", "/work/demo/tests/a.py", PYTEST_PASSED),
        ("cargo test", "--manifest-path Cargo.toml", "--manifest-path /work/demo/Cargo.toml", CARGO_TEST_ONE_BINARY),
        ("cargo test", "--manifest-path=Cargo.toml", "--manifest-path=/work/demo/Cargo.toml", CARGO_TEST_ONE_BINARY),
        ("mypy", "--config-file mypy.ini src", "--config-file /work/demo/mypy.ini /work/demo/src", CLEAN_EXIT),
        ("tsc --noEmit", "-p tsconfig.json", "-p /work/demo/tsconfig.json", CLEAN_EXIT),
        ("ruff check", "src", "/work/demo/src", CLEAN_EXIT),
    ];
    for (program, relative_arguments, absolute_arguments, output) in cases {
        let relative = format!("cd svc && {program} {relative_arguments}");
        let absolute = format!("cd svc && {program} {absolute_arguments}");
        assert!(is_passed(&completed_in(&relative, output, DEMO_ROOT)), "{relative}");
        assert_not_passed(&completed_in(&absolute, output, DEMO_ROOT), &absolute);
        let relative_identity = check_evidence::identify(&relative, DEMO_ROOT).unwrap();
        let absolute_identity = check_evidence::identify(&absolute, DEMO_ROOT).unwrap();
        assert_ne!(relative_identity.key(), absolute_identity.key(), "{absolute}");
    }
}

#[test]
fn an_absolute_path_inside_the_working_directory_equals_the_relative_one() {
    let relative = check_evidence::identify("cd svc && pytest tests/a.py", DEMO_ROOT).unwrap();
    let absolute = check_evidence::identify("cd svc && pytest /work/demo/svc/tests/a.py", DEMO_ROOT).unwrap();
    assert_eq!(relative, absolute);
    assert_eq!(absolute.normalized, "pytest tests/a.py");
    assert!(is_passed(&completed_in("cd svc && pytest /work/demo/svc/tests/a.py", PYTEST_PASSED, DEMO_ROOT)));
    assert_eq!(
        check_evidence::identify("pytest /work/demo/svc/tests/a.py", DEMO_ROOT).unwrap().normalized,
        "pytest svc/tests/a.py"
    );
}

#[test]
fn a_failed_check_in_another_directory_does_not_verify_a_fix_through_an_absolute_path() {
    use std::borrow::Cow;
    use tabularium::resolution::{classify, Resolution, Step};
    use tabularium::stored_verdict::StoredVerdict;
    let target = check_evidence::identify("cd svc && pytest tests/a.py", DEMO_ROOT).unwrap();
    let paths = vec!["svc/src/a.py".to_string()];
    let colliding_pass = "cd svc && pytest /work/demo/tests/a.py";
    let chunk_of = |command: &str| Cow::Owned(format!("[command_execution] (completed)\nInput: {command}\nOutput: {PYTEST_PASSED}"));
    let steps = [
        Step::Edit { paths: &paths, diff: "+x" },
        Step::Command {
            command: colliding_pass,
            status: "completed",
            output: PYTEST_PASSED,
            chunk_text: chunk_of(colliding_pass),
            workspace_root: DEMO_ROOT,
            at: "t2",
            seq: 2,
            stored: &StoredVerdict::NONE,
        },
    ];
    assert_eq!(classify(Some(&target), &steps).resolution, Resolution::Attempted);
    let same_check = "cd svc && pytest tests/a.py";
    let honest_steps = [
        Step::Edit { paths: &paths, diff: "+x" },
        Step::Command {
            command: same_check,
            status: "completed",
            output: PYTEST_PASSED,
            chunk_text: chunk_of(same_check),
            workspace_root: DEMO_ROOT,
            at: "t2",
            seq: 2,
            stored: &StoredVerdict::NONE,
        },
    ];
    assert_eq!(classify(Some(&target), &honest_steps).resolution, Resolution::Verified);
}

#[test]
fn go_packages_keep_the_dot_slash_that_separates_local_from_standard_library() {
    assert_ne!(normalized("go test ./errors"), normalized("go test errors"));
    assert_ne!(normalized("go test ./..."), normalized("go test ..."));
    assert_ne!(
        check_evidence::identify("go test ./errors", "").unwrap().key(),
        check_evidence::identify("go test errors", "").unwrap().key()
    );
    assert_eq!(
        check_evidence::identify("go test /work/demo/errors", DEMO_ROOT).unwrap().normalized,
        "go test ./errors"
    );
    assert_eq!(check_evidence::identify("go test /work/demo/...", DEMO_ROOT).unwrap().normalized, "go test ./...");
    assert_eq!(check_evidence::identify("go test /work/demo", DEMO_ROOT).unwrap().normalized, "go test .");
}

#[test]
fn only_zero_filtered_out_is_a_complete_cargo_result() {
    for filtered in [1, 5, 400] {
        let output = format!("running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; {filtered} filtered out; finished in 0.00s\n");
        assert_not_passed(&completed("cargo test", &output), &format!("{filtered} filtered out"));
    }
    let unfiltered = "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";
    assert!(is_passed(&completed("cargo test", unfiltered)));
}

#[test]
fn a_directory_or_path_that_climbs_out_of_the_workspace_is_unproven() {
    let cargo_ok = CARGO_TEST_ONE_BINARY;
    let cases: Vec<(&str, &str)> = vec![
        ("cd .. && cargo test", cargo_ok),
        ("cd ../../other-repo && cargo test", cargo_ok),
        ("cd a/../../other-repo && cargo test", cargo_ok),
        ("cd svc/.. && cargo test", cargo_ok),
        ("cargo test --manifest-path ../other/Cargo.toml", cargo_ok),
        ("cargo test --manifest-path=a/../../other/Cargo.toml", cargo_ok),
        ("cargo test --manifest-path /tmp/dummy/Cargo.toml", cargo_ok),
        ("cargo test --manifest-path=/tmp/dummy/Cargo.toml", cargo_ok),
        ("pytest /tmp/x.py", PYTEST_PASSED),
        ("pytest ../x.py", PYTEST_PASSED),
        ("pytest /work/demo/../x.py", PYTEST_PASSED),
        ("ruff check /tmp/empty", CLEAN_EXIT),
        ("ruff check ..", CLEAN_EXIT),
        ("tsc --noEmit -p /tmp/tsconfig.json", CLEAN_EXIT),
        ("tsc --noEmit -p ../tsconfig.json", CLEAN_EXIT),
        ("mypy --config-file /dev/null /tmp/empty.py", CLEAN_EXIT),
        ("mypy ../src", CLEAN_EXIT),
        ("go test ../other/...", GO_TEST_PASSED),
        ("go test /tmp/other", GO_TEST_PASSED),
    ];
    for (command, output) in cases {
        let verdict = completed_in(command, output, DEMO_ROOT);
        assert_eq!(verdict, CheckRun::Unproven(Unproven::UnsupportedShape), "{command}");
        let without_root = completed(command, output);
        assert_not_passed(&without_root, command);
        let identity = check_evidence::identify(command, DEMO_ROOT).unwrap();
        assert!(identity.key().starts_with("compound:"), "{command}");
    }
    assert!(is_passed(&completed_in("cargo test --manifest-path /work/demo/Cargo.toml", cargo_ok, DEMO_ROOT)));
}

#[test]
fn a_go_run_served_entirely_from_the_cache_is_not_a_pass() {
    for output in [
        "ok  \texample.com/demo/a\t(cached)\n",
        "ok  \texample.com/demo/a\t(cached)\nok  \texample.com/demo/b\t(cached)\n",
        "ok  \texample.com/demo/a\t(cached)\n?   \texample.com/demo/b\t[no test files]\n",
    ] {
        assert_not_passed(&completed("go test ./...", output), output);
    }
    assert!(is_passed(&completed("go test ./...", "ok  \texample.com/demo/a\t(cached)\nok  \texample.com/demo/b\t0.3s\n")));
}

#[test]
fn json_execution_context_decides_the_directory_or_leaves_the_check_unproven() {
    let chunk = |input: &str| format!("[command_execution] (completed)\nInput: {input}\nOutput: x");
    let command_in = |input: &str, root: &str| check_evidence::parse_command_chunk_in(&chunk(input), root).unwrap().command;
    let verdict_in = |input: &str, root: &str| completed_in(&command_in(input, root), CARGO_TEST_ONE_BINARY, root);

    assert!(is_passed(&verdict_in(r#"{"command":"cargo test"}"#, DEMO_ROOT)));
    assert!(is_passed(&verdict_in(r#"{"command":"cargo test","env":{},"workdir":null}"#, DEMO_ROOT)));
    assert!(is_passed(&verdict_in(r#"{"command":"cargo test","workdir":"/work/demo"}"#, DEMO_ROOT)));
    let in_service = completed_in(&command_in(r#"{"command":"cargo test","workdir":"/work/demo/svc/"}"#, DEMO_ROOT), CARGO_TEST_ONE_BINARY, DEMO_ROOT);
    assert_eq!(in_service.identity().unwrap().scope.working_dirs, vec!["svc"]);
    let from_cwd = completed_in(&command_in(r#"{"cmd":["cargo","test"],"cwd":"/work/demo/svc"}"#, DEMO_ROOT), CARGO_TEST_ONE_BINARY, DEMO_ROOT);
    assert_eq!(from_cwd.identity().unwrap(), in_service.identity().unwrap());

    for input in [
        r#"{"command":"cargo test","workdir":"/tmp/other-repo"}"#,
        r#"{"command":"cargo test","cwd":"/tmp/other-repo"}"#,
        r#"{"command":"cargo test","working_dir":"/tmp/other-repo"}"#,
        r#"{"command":"cargo test","workdir":"/work/demo/../other"}"#,
        r#"{"command":"cargo test","workdir":"svc"}"#,
        r#"{"command":"cargo test","workdir":""}"#,
        r#"{"command":"cargo test","workdir":["svc"]}"#,
        r#"{"command":"cargo test","env":{"RUSTFLAGS":"--cap-lints=allow"}}"#,
        r#"{"command":"cargo test","env":"x"}"#,
        r#"{"cmd":["cargo","test"],"workdir":"/tmp/other-repo"}"#,
        r#"{"command":"cargo test","description":"run the tests","extra":"... [+400 chars]"}"#,
    ] {
        assert_not_passed(&verdict_in(input, DEMO_ROOT), input);
        assert_not_passed(&verdict_in(input, ""), input);
        let command = command_in(input, DEMO_ROOT);
        assert!(check_evidence::identify(&command, DEMO_ROOT).unwrap().key().starts_with("compound:"), "{input}");
    }
    let outside_workdir = command_in(r#"{"command":"cargo test","workdir":"/tmp/other-repo"}"#, DEMO_ROOT);
    assert_eq!(completed_in(&outside_workdir, CARGO_TEST_ONE_BINARY, DEMO_ROOT), CheckRun::Unproven(Unproven::UnsupportedShape));
    let marked = command_in(r#"{"command":"cargo test","description":"run the tests","extra":"x ... [+400 chars]"}"#, DEMO_ROOT);
    assert_eq!(completed_in(&marked, CARGO_TEST_ONE_BINARY, DEMO_ROOT), CheckRun::Unproven(Unproven::Truncated));
}

#[test]
fn an_input_that_starts_with_a_brace_is_a_command_only_when_it_is_a_complete_json_command_object() {
    let exit_zero = "Command exited with code 0.\n\nNo output from the command.";
    let verdict_of_input = |input: &str, output: &str| {
        let chunk = format!("[command_execution] (completed)\nInput: {input}\nOutput: {output}");
        let parsed = check_evidence::parse_command_chunk_in(&chunk, DEMO_ROOT).unwrap();
        completed_in(&parsed.command, &parsed.output, DEMO_ROOT)
    };
    let cases = [
        ("{ echo '{\"command\":\"tsc --noEmit\"}' > /dev/null; }", exit_zero),
        ("{\"command\":\"tsc --noEmit\",\"cwd\"", exit_zero),
        ("{\"command\":\"cargo test\",\"description\":\"cut before workdir", CARGO_TEST_ONE_BINARY),
        ("{\"command\":\"cargo test\",\"workdir\":\"/tmp/other-repo\",\"description\":\"run th", CARGO_TEST_ONE_BINARY),
        ("{\"command\":\"cargo test\",\"env\":{\"A\":\"1\"},\"description\":\"run th", CARGO_TEST_ONE_BINARY),
        ("{\"command\":\"cargo test\",\"description\":\"run the tests ... [+400 chars]", CARGO_TEST_ONE_BINARY),
        ("{\"command\":123}", exit_zero),
        ("{\"command\":\"tsc --noEmit\"", exit_zero),
    ];
    for (input, output) in cases {
        assert_eq!(verdict_of_input(input, output), CheckRun::NotACheck, "{input}");
    }
    assert!(is_passed(&verdict_of_input("{\"command\":\"tsc --noEmit\"}", exit_zero)));
}

#[test]
fn cut_json_is_never_passed_or_failed_and_is_unsupported_when_it_names_a_check_outside_quotes() {
    let failing = "Command exited with code 2.\n\nCommand output:\na.ts(1,1): error TS1005";
    let verdict_of_input = |input: &str, status: &str, output: &str| {
        let chunk = format!("[command_execution] ({status})\nInput: {input}\nOutput: {output}");
        let parsed = check_evidence::parse_command_chunk_in(&chunk, DEMO_ROOT).unwrap();
        run(&parsed.command, status, output)
    };
    let clean = "Command exited with code 0.\n\nNo output from the command.";
    for input in ["{\"command\":\"tsc --noEmit", "{\"cmd\":[\"tsc\",\"--noEmit\"", "{\"command\":\"tsc --noEmit\",\"workdir\":\"/tmp/x"] {
        for (status, output) in [("completed", clean), ("completed", failing), ("failed", failing)] {
            let verdict = verdict_of_input(input, status, output);
            assert!(matches!(verdict, CheckRun::NotACheck | CheckRun::Unproven(_)), "{input} [{status}]: {verdict:?}");
        }
    }
    assert_eq!(verdict_of_input("{\"command\":\"tsc --noEmit", "completed", clean), CheckRun::Unproven(Unproven::UnsupportedShape));
    assert_eq!(verdict_of_input("{\"command\":\"tsc --noEmit\"", "completed", clean), CheckRun::NotACheck);
}

#[test]
fn a_cmd_array_with_a_part_that_is_not_a_string_is_never_passed() {
    let exit_zero = "Command exited with code 0.\n\nNo output from the command.";
    let verdict_of_input = |input: &str, output: &str| {
        let chunk = format!("[command_execution] (completed)\nInput: {input}\nOutput: x");
        let parsed = check_evidence::parse_command_chunk_in(&chunk, DEMO_ROOT).unwrap();
        completed_in(&parsed.command, output, DEMO_ROOT)
    };
    for input in [
        r#"{"cmd":["tsc","--noEmit",123,false,null]}"#,
        r#"{"cmd":["tsc","--noEmit",null]}"#,
        r#"{"command":["tsc","--noEmit",{"a":1}]}"#,
    ] {
        assert_not_passed(&verdict_of_input(input, exit_zero), input);
    }
    assert!(is_passed(&verdict_of_input(r#"{"cmd":["tsc","--noEmit"]}"#, exit_zero)));
}

#[test]
fn a_json_input_with_two_command_keys_or_an_unreadable_one_is_neither_passed_nor_failed() {
    let clean = "Command exited with code 0.\n\nNo output from the command.";
    let failing = "Command exited with code 2.\n\nCommand output:\na.ts(1,1): error TS1005";
    let verdict_of_input = |input: &str, status: &str, output: &str| {
        let chunk = format!("[command_execution] ({status})\nInput: {input}\nOutput: x");
        let parsed = check_evidence::parse_command_chunk_in(&chunk, DEMO_ROOT).unwrap();
        run(&parsed.command, status, output)
    };
    for input in [
        r#"{"command":123,"cmd":"tsc --noEmit"}"#,
        r#"{"command":"tsc --noEmit","cmd":["rm","-rf","/"]}"#,
        r#"{"command":"tsc --noEmit","cmd":"tsc --noEmit"}"#,
        r#"{"command":null,"cmd":"tsc --noEmit"}"#,
        r#"{"command":{"a":1},"cmd":["tsc","--noEmit"]}"#,
        r#"{"cmd":[123,"tsc","--noEmit"]}"#,
        r#"{"cmd":["tsc","--noEmit",null]}"#,
        r#"{"command":["tsc","--noEmit",{"a":1}]}"#,
        r#"{"command":["tsc","--noEmit"],"cmd":123}"#,
    ] {
        let passed = verdict_of_input(input, "completed", clean);
        assert!(matches!(passed, CheckRun::NotACheck | CheckRun::Unproven(_)), "{input}: {passed:?}");
        for status in ["completed", "failed"] {
            let failed = verdict_of_input(input, status, failing);
            assert!(matches!(failed, CheckRun::NotACheck | CheckRun::Unproven(_)), "{input} [{status}]: {failed:?}");
        }
    }
    assert!(is_passed(&verdict_of_input(r#"{"cmd":["tsc","--noEmit"]}"#, "completed", clean)));
    assert!(is_passed(&verdict_of_input(r#"{"command":"tsc --noEmit","description":"type check"}"#, "completed", clean)));
    assert_eq!(verdict_of_input(r#"{"cmd":["tsc","--noEmit"]}"#, "failed", failing), CheckRun::Failed);
}

#[test]
fn directory_keys_that_resolve_to_different_places_are_never_passed() {
    let verdict_of_input = |input: &str| {
        let chunk = format!("[command_execution] (completed)\nInput: {input}\nOutput: x");
        let parsed = check_evidence::parse_command_chunk_in(&chunk, DEMO_ROOT).unwrap();
        completed_in(&parsed.command, CARGO_TEST_ONE_BINARY, DEMO_ROOT)
    };
    for input in [
        r#"{"command":"cargo test","workdir":"/work/demo/svc","cwd":"/work/demo"}"#,
        r#"{"command":"cargo test","cwd":"/work/demo","workdir":"/work/demo/svc"}"#,
        r#"{"command":"cargo test","cwd":"/work/demo/a","working_dir":"/work/demo/b"}"#,
        r#"{"command":"cargo test","workdir":"/work/demo","cwd":"/work/demo/svc","working_dir":"/work/demo/svc"}"#,
    ] {
        assert_not_passed(&verdict_of_input(input), input);
    }
    let agreeing = verdict_of_input(r#"{"command":"cargo test","workdir":"/work/demo/svc","cwd":"/work/demo/svc/"}"#);
    assert_eq!(agreeing.identity().unwrap().scope.working_dirs, vec!["svc"]);
    assert!(is_passed(&verdict_of_input(r#"{"command":"cargo test","workdir":"/work/demo","cwd":"/work/demo"}"#)));
}

#[test]
fn a_check_named_inside_a_quoted_argument_is_not_a_check_and_a_failed_prefix_is_not_a_failed_check() {
    for command in [
        "git commit -m \"fix; cargo test\"",
        "git commit -m \"summary\ncargo test passes\"",
        "git commit -m 'summary\ncargo test passes'",
        "git commit -m \"summary\\ncargo test passes\"",
        "echo 'a && cargo test'",
        "git commit -m \"fix | cargo test\"",
    ] {
        assert_eq!(run(command, "failed", "error: pathspec did not match"), CheckRun::NotACheck, "{command}");
        assert_eq!(run(command, "failed", ""), CheckRun::NotACheck, "{command}");
        assert!(check_evidence::identify(command, "").is_none(), "{command}");
    }
    assert_eq!(run("false && cargo test", "failed", ""), CheckRun::Unproven(Unproven::UnsupportedShape));
    assert_eq!(run("false && cargo test", "failed", "Command exited with code 1.\n\nNo output from the command."), CheckRun::Unproven(Unproven::UnsupportedShape));
    assert_eq!(run("test -f Cargo.lock && cargo test", "failed", "Command exited with code 1.\n\nNo output from the command."), CheckRun::Unproven(Unproven::UnsupportedShape));
    assert_eq!(run("bash -lc 'cd x && cargo test'", "failed", "Command exited with code 1.\n\nNo output from the command."), CheckRun::NotACheck);
    assert_eq!(run("echo start; cargo test", "failed", "Command exited with code 1.\n\nNo output from the command."), CheckRun::Unproven(Unproven::UnsupportedShape));
    assert_eq!(run("echo start\ncargo test", "failed", "test result: FAILED. 1 passed; 1 failed"), CheckRun::Unproven(Unproven::UnsupportedShape));
    assert_eq!(run("bash -c 'cargo test' && echo done", "failed", "test result: FAILED. 1 passed; 1 failed"), CheckRun::NotACheck);
}

#[test]
fn counts_that_overflow_are_not_a_complete_cargo_result() {
    for output in [
        "running 18446744073709551615 tests\ntest result: ok. 18446744073709551615 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n",
        "running 3 tests\ntest result: ok. 3 passed; 0 failed; 99999999999999999999 ignored; 0 measured; 0 filtered out\n",
        "running 3 tests\ntest result: ok. 99999999999999999999 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
    ] {
        assert_not_passed(&completed("cargo test", output), output);
    }
    let two_binaries_overflow = concat!(
        "running 18446744073709551615 tests\n",
        "test result: ok. 18446744073709551615 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
        "running 1 test\n",
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
    );
    assert_not_passed(&completed("cargo test", two_binaries_overflow), "two binaries whose passed counts overflow");
}

#[test]
fn the_exit_code_header_is_read_strictly() {
    let header_then = |header: &str, body: &str| format!("{header}\n\nCommand output:\n{body}");
    for header in [
        "Command exited with code 00.",
        "Command exited with code 01.",
        "Command exited with code 000.",
        "Command exited with code 0 .",
        "Command exited with code -0.",
        "\u{feff}Command exited with code 01.",
        "\u{feff}Command exited with code 00.",
        "Duration: \nCommand exited with code 0.",
        "Duration: .\nCommand exited with code 0.",
        "Duration: soon\nCommand exited with code 0.",
        "Duration: hms\nCommand exited with code 0.",
    ] {
        assert_not_passed(&completed("cargo test", &header_then(header, CARGO_TEST_ONE_BINARY)), header);
        assert_not_passed(&completed("tsc --noEmit", &header_then(header, "Checked 4 files")), header);
    }
    for output in [
        "Command exited with code 0.\n\nNo output from the command.\nmore text",
        "Command exited with code 0.\n\nNo output from the command. more",
        "Command exited with code 0.\n\nNo output from the command.\ntest result: ok. 3 passed",
    ] {
        assert_not_passed(&completed("tsc --noEmit", output), output);
        assert_not_passed(&completed("cargo test", &format!("{output}\n{CARGO_TEST_ONE_BINARY}")), output);
    }
    assert!(is_passed(&completed("tsc --noEmit", "Command exited with code 0.\n\nNo output from the command.\n")));
    assert!(is_passed(&completed("tsc --noEmit", "Duration: 0.4s\nCommand exited with code 0.\n\nNo output from the command.")));
    assert!(is_passed(&completed("tsc --noEmit", "Duration: 1h2m3s\nCommand exited with code 0.\n\nCommand output:\nChecked")));
    assert!(is_passed(&completed("cargo test", &exit_zero_with(CARGO_TEST_ONE_BINARY))));
}

#[test]
fn a_leading_byte_order_mark_is_ignored_for_a_true_pass_and_never_hides_a_failure() {
    let bom = "\u{feff}";
    assert!(is_passed(&completed("tsc --noEmit", &format!("{bom}{CLEAN_EXIT}"))));
    assert!(is_passed(&completed("cargo test", &format!("{bom}{}", exit_zero_with(CARGO_TEST_ONE_BINARY)))));
    assert_eq!(completed("tsc --noEmit", &format!("{bom}Command exited with code 2.\n\nCommand output:\nerror")), CheckRun::Failed);
    assert_not_passed(&completed("cargo test", &format!("{bom}Command exited with code 01.\n\nCommand output:\n{CARGO_TEST_ONE_BINARY}")), "bom 01");
}

#[test]
fn a_tool_that_checked_zero_files_has_proven_nothing() {
    for (command, body) in [
        ("ruff check .", "No Python files found under the given path(s)"),
        ("ruff check src", "warning: No Python files found under the given path(s)"),
        ("ruff format --check src", "0 files left unchanged"),
        ("ruff format --check src", "0 files already formatted"),
        ("mypy src", "Success: no issues found in 0 source files"),
        ("mypy src", "There are no .py[i] files in directory 'src'"),
    ] {
        assert_not_passed(&completed(command, &exit_zero_with(body)), &format!("{command}: {body}"));
    }
    assert!(is_passed(&completed("mypy src", &exit_zero_with("Success: no issues found in 10 source files"))));
    assert!(is_passed(&completed("ruff format --check src", &exit_zero_with("10 files already formatted"))));
    assert!(is_passed(&completed("ruff check .", &exit_zero_with("All checks passed!"))));
}

fn parse_in(chunk: &str) -> check_evidence::CommandChunk {
    check_evidence::parse_command_chunk_in(chunk, "").unwrap()
}

#[test]
fn an_input_that_contains_the_output_marker_has_no_boundary_and_is_never_a_plain_check() {
    for (input, status) in [
        ("echo '\nOutput: x' && cargo test --all-features", "completed"),
        ("echo '\nOutput: x' && cargo test --all-features", "failed"),
        ("cat <<'EOF' > /tmp/note\nOutput: fake\nEOF\ncargo test --all-features", "failed"),
        ("echo '\nOutput: x' && echo '#[ignore]' >> tests/api.rs", "completed"),
    ] {
        let chunk = format!("[command_execution] ({status})\nInput: {input}\nOutput: FAILED. 1 passed; 1 failed");
        let parsed = parse_in(&chunk);
        assert!(parsed.command.contains("#[ignore]") || parsed.command.contains("cargo test"), "{input}");
        let verdict = run(&parsed.command, status, &parsed.output);
        assert!(matches!(verdict, CheckRun::NotACheck | CheckRun::Unproven(_)), "{input}: {verdict:?}");
        assert!(!is_passed(&verdict) && verdict != CheckRun::Failed, "{input}");
    }
    let hidden_skip = "[command_execution] (completed)\nInput: echo '\nOutput: x' && echo '#[ignore]' >> tests/api.rs\nOutput: ";
    assert!(tabularium::resolution::shell_edit_introduces_skip(hidden_skip, &parse_in(hidden_skip).command, ""));
    let hidden_check = "[command_execution] (completed)\nInput: echo '\nOutput: x' && cargo test --all-features\nOutput: FAILED";
    let hidden_command = parse_in(hidden_check).command;
    assert!(!check_evidence::is_inert_follow_up(hidden_check, &hidden_command, "completed"));
    let single_marker = "[command_execution] (completed)\nInput: cargo test --locked\nOutput: test result: ok";
    assert_eq!(parse_in(single_marker).command, "cargo test --locked");
}

#[test]
fn json_keys_outside_the_known_shapes_make_the_command_not_plain() {
    let verdict_of_input = |input: &str| {
        let chunk = format!("[command_execution] (completed)\nInput: {input}\nOutput: x");
        let parsed = check_evidence::parse_command_chunk_in(&chunk, DEMO_ROOT).unwrap();
        completed_in(&parsed.command, CARGO_TEST_ONE_BINARY, DEMO_ROOT)
    };
    for input in [
        r#"{"command":"cargo test --locked","args":["--","--skip","slow"]}"#,
        r#"{"command":"cargo test --locked","workingDirectory":"/tmp/other"}"#,
        r#"{"command":"cargo test --locked","environment":{"PYTEST_ADDOPTS":"-k nothing"}}"#,
        r#"{"cmd":["cargo","test","--locked"],"workdir":"/work/demo","shell":"sh -c"}"#,
    ] {
        assert_not_passed(&verdict_of_input(input), input);
    }
    for input in [
        r#"{"command":"cargo test --locked","workdir":"/work/demo"}"#,
        r#"{"cmd":["cargo","test","--locked"],"workdir":"/work/demo"}"#,
        r#"{"command":"cargo test --locked","description":"run","timeout":120000,"run_in_background":false}"#,
        r#"{"cmd":["cargo","test","--locked"],"timeout_ms":60000,"with_escalated_permissions":false,"justification":"x"}"#,
    ] {
        assert!(is_passed(&verdict_of_input(input)), "{input}");
    }
}

#[test]
fn the_contents_of_a_json_env_stay_in_the_command_text_for_the_block_scans() {
    let command_of = |input: &str| parse_in(&format!("[command_execution] (completed)\nInput: {input}\nOutput: x")).command;
    let hidden_check = command_of(r#"{"command":"sh -c \"$CMD\"","env":{"CMD":"cargo test --all-features"}}"#);
    assert!(hidden_check.contains("cargo test --all-features"), "{hidden_check}");
    let hidden_skip = command_of(r#"{"command":"python3 run.py","env":{"PYTEST_ADDOPTS":"-k 'not slow'"}}"#);
    assert!(hidden_skip.contains("PYTEST_ADDOPTS"), "{hidden_skip}");
    assert!(tabularium::resolution::shell_edit_introduces_skip(&hidden_skip, &hidden_skip, ""));
    assert_eq!(command_of(r#"{"command":"cargo test --locked","env":{}}"#), "cargo test --locked");
}

fn inert(command: &str) -> bool {
    let chunk = format!("[command_execution] (completed)\nInput: {command}\nOutput: x");
    check_evidence::is_inert_follow_up(&chunk, command, "completed")
}

#[test]
fn read_and_version_control_commands_without_shell_syntax_are_inert_follow_ups() {
    for command in [
        "git status",
        "git status --short",
        "git diff --stat",
        "git diff --ignore-space-change",
        "git log --oneline -3",
        "git show HEAD",
        "git add app.py test_app.py",
        "git commit -m \"update its config and results cleanly\"",
        "git commit -m \"make check stricter\"",
        "git commit -m 'run cargo test later'",
        "git rev-parse HEAD",
        "git branch",
        "ls",
        "ls -la src",
        "pwd",
        "cat Cargo.toml",
        "head -n 5 main_test.go",
        "tail -n 5 pnpm-lock.yaml",
        "wc -l src/app.test.ts",
        "grep -rn todo src",
        "rg -n todo src",
        "rg --ignore-case todo src",
        "echo done",
    ] {
        assert!(inert(command), "{command}");
    }
}

#[test]
fn a_follow_up_that_exited_non_zero_or_hides_its_program_is_not_inert() {
    let failed_commit = "[command_execution] (completed)\nInput: git commit -m \"fix parser\"\nOutput: Command exited with code 1.\n\nCommand output:\ncargo-fmt....Failed\n- files were modified by this hook";
    assert!(!check_evidence::is_inert_follow_up(failed_commit, "git commit -m \"fix parser\"", "completed"));
    let clean_commit = "[command_execution] (completed)\nInput: git commit -m \"fix parser\"\nOutput: Command exited with code 0.\n\nCommand output:\n[main 1a2b3c4] fix parser";
    assert!(check_evidence::is_inert_follow_up(clean_commit, "git commit -m \"fix parser\"", "completed"));
    for (command, output) in [
        ("git log --oneline -3", "Command exited with code 0.\n\nCommand output:\na1b2c3d fix: handle timed out requests"),
        ("git commit -m \"fix: error → fix ranking\"", "Command exited with code 0.\n\nCommand output:\n[main 1a2b3c4] fix: error → fix ranking"),
        ("rg -n todo src", "src/lib.rs:3: // todo — tidy"),
    ] {
        let chunk = format!("[command_execution] (completed)\nInput: {command}\nOutput: {output}");
        assert!(check_evidence::is_inert_follow_up(&chunk, command, "completed"), "{command}");
    }
    let headerless_timeout = "[command_execution] (completed)\nInput: git status\nOutput: fatal: operation timed out";
    assert!(!check_evidence::is_inert_follow_up(headerless_timeout, "git status", "completed"));
    for command in ["'git status'", "\"git status\"", "git\u{00a0}status", "git\u{000b}status", "git add -e src/lib.rs", "git commit -e", "git branch --edit-description", "git diff --ext-diff"] {
        let chunk = format!("[command_execution] (completed)\nInput: {command}\nOutput: ok");
        assert!(!check_evidence::is_inert_follow_up(&chunk, command, "completed"), "{command}");
    }
}

#[test]
fn anything_that_can_write_run_chain_or_hide_a_command_is_not_an_inert_follow_up() {
    for command in [
        "make tests",
        "npm run tests",
        "pnpm --silent typecheck",
        "\\ruff check .",
        "\\tsc --noEmit",
        ".\\node_modules\\.bin\\jest",
        "pytest3 -q",
        "bash -c'cargo test'",
        "cargo fmt",
        "cargo test --locked",
        "sed -i 's/a/b/' src/lib.rs",
        "git -c core.hooksPath=x commit -m x",
        "git --git-dir=other status",
        "git --exec-path=x status",
        "git --work-tree=x status",
        "git apply patch.diff",
        "git checkout main",
        "git diff --output=tests/test_a.py",
        "git",
        "rg --pre ./x foo",
        "rg --pre=./x foo",
        "rg --pre-glob '*.x' foo",
        "rg \"--pre\" ./x foo",
        "rg --hostname-bin=./x foo",
        "git status; cargo test",
        "git status && cargo test",
        "git status | tail",
        "git status & cargo test",
        "git status > out.txt",
        "echo hi >> tests/api.rs",
        "cat < Cargo.toml",
        "echo $(cargo test)",
        "echo `cargo test`",
        "echo ${HOME}",
        "echo $HOME",
        "echo \"a;b\"",
        "git commit -m \"a (b)\"",
        "echo \"{a,b}\"",
        "ls \\; cargo test",
        "git status\ncargo test",
        "git status\rcargo test",
        "FOO=1 git status",
        "env git status",
        "sh -c 'git status'",
        "",
        "   ",
        "git status [+120 chars]",
    ] {
        assert!(!inert(command), "{command:?}");
    }
}

#[test]
fn only_a_completed_status_and_a_single_output_boundary_make_a_follow_up_inert() {
    let chunk = "[command_execution] (completed)\nInput: git status\nOutput: On branch main";
    assert!(check_evidence::is_inert_follow_up(chunk, "git status", "completed"));
    for status in ["failed", "cancelled", "declined", "running", "", "Completed"] {
        assert!(!check_evidence::is_inert_follow_up(chunk, "git status", status), "{status}");
    }
    let two_boundaries = "[command_execution] (completed)\nInput: git status\nOutput: x\nOutput: cargo test";
    assert!(!check_evidence::is_inert_follow_up(two_boundaries, "git status", "completed"));
}

#[test]
fn json_context_that_the_command_does_not_resolve_makes_it_not_inert() {
    let command_of = |input: &str| {
        let chunk = format!("[command_execution] (completed)\nInput: {input}\nOutput: x");
        let parsed = check_evidence::parse_command_chunk_in(&chunk, DEMO_ROOT).unwrap();
        check_evidence::is_inert_follow_up(&chunk, &parsed.command, "completed")
    };
    assert!(command_of(r#"{"command":"git status"}"#));
    assert!(command_of(r#"{"command":"git status","workdir":"/work/demo","description":"look"}"#));
    assert!(command_of(r#"{"cmd":["git","commit","-m","update its config"]}"#));
    assert!(!command_of(r#"{"command":"git status","workdir":"/elsewhere"}"#));
    assert!(!command_of(r#"{"command":"git status","workingDirectory":"/work/demo"}"#));
    assert!(!command_of(r#"{"command":"git status","env":{"GIT_EXTERNAL_DIFF":"x"}}"#));
    assert!(!command_of(r#"{"command":"git status","shell":"sh -c"}"#));
}

#[test]
fn a_plain_check_with_an_absolute_path_inside_the_workspace_root_is_still_exempt_from_the_skip_scan() {
    let command = "pytest /work/demo/tests/test_a.py";
    let chunk = format!("[command_execution] (completed)\nInput: {command}\nOutput: 1 passed in 0.01s");
    assert!(check_evidence::is_one_plain_check_chunk(&chunk, command, DEMO_ROOT));
    assert!(!check_evidence::is_one_plain_check_chunk(&chunk, command, ""));
    assert!(!check_evidence::is_one_plain_check_chunk(&chunk, command, "/other"));
    let output_with_skip = format!("[command_execution] (completed)\nInput: {command}\nOutput: 1 passed, mentions #[ignore] in the output");
    assert!(!tabularium::resolution::shell_edit_introduces_skip(&output_with_skip, command, DEMO_ROOT));
    assert!(tabularium::resolution::shell_edit_introduces_skip(&output_with_skip, command, ""));
}

#[test]
fn a_redaction_marker_in_the_command_or_output_is_never_a_pass() {
    let clippy = "cargo clippy --locked --all-targets -- -D warnings";
    let finished = "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 4.2s";
    assert!(is_passed(&completed(clippy, &format!("    Checking dep v1.0.0\n{finished}"))));
    for output in [
        format!("    Checking dep v1.0.0\n[REDACTED:PRIVATE_KEY]\n{finished}"),
        format!("    Checking dep v1.0.0 token=[REDACTED:SECRET]\n{finished}"),
    ] {
        assert_eq!(completed(clippy, &output), CheckRun::Unproven(Unproven::Redacted), "{output}");
    }
    let ruff_exit_zero = "Command exited with code 0.\n\nCommand output:\n[REDACTED:PRIVATE_KEY]";
    assert_eq!(completed("ruff check .", ruff_exit_zero), CheckRun::Unproven(Unproven::Redacted));
    let visible_failure = "error[E0599]: no method named `x` found\nkey [REDACTED:API_KEY]\ntest result: FAILED";
    assert_eq!(completed("cargo test --locked", visible_failure), CheckRun::Failed);
}

fn inert_with_output(command: &str, output: &str) -> bool {
    let chunk = format!("[command_execution] (completed)\nInput: {command}\nOutput: {output}");
    check_evidence::is_inert_follow_up(&chunk, command, "completed")
}

#[test]
fn a_follow_up_with_a_redaction_marker_or_an_unstripped_escape_is_not_inert() {
    assert!(inert_with_output("git commit -m fix", "[main 1a2b3c4] fix"));
    assert!(inert_with_output("cat build.log", "build step\n\x1b[32mok\x1b[0m"));
    for (command, output) in [
        ("git commit -m fix", "[main 1a2b3c4] fix\n[REDACTED:PRIVATE_KEY]"),
        ("git status --token=[REDACTED:SECRET] -rf src", "On branch main"),
        ("echo TOKEN=[REDACTED:SECRET] -rf src", "done"),
        ("cat build.log", "build step\n\x1b(Bexited with code 1"),
        ("cat build.log", "build step\n\x1b(Bpanicked at src/main.rs:3:1"),
        ("cat build.log", "build step\n\u{9b}31mtimed out"),
    ] {
        assert!(!inert_with_output(command, output), "{command}: {output:?}");
    }
}

#[test]
fn a_redaction_marker_hidden_inside_a_terminal_sequence_is_never_a_pass() {
    let clippy = "cargo clippy --locked --all-targets -- -D warnings";
    let finished = "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.0s";
    for output in [
        format!("    Checking demo v0.1.0\n\x1b]0;[REDACTED:PRIVATE_KEY]\x07\n{finished}"),
        format!("    Checking demo v0.1.0\n\x1b[REDACTED:PRIVATE_KEY]\n{finished}"),
        format!("    Checking demo v0.1.0\n\x1b]8;;https://[REDACTED:URL_CREDENTIALS]@example.com\x07repo\x1b]8;;\x07\n{finished}"),
    ] {
        assert!(!is_passed(&completed(clippy, &output)), "{output:?}");
    }
    for output in ["[main 1a2b3c4] fix\n\x1b[REDACTED:PRIVATE_KEY]", "[main 1a2b3c4] fix\n\x1b]0;[REDACTED:PRIVATE_KEY]\x07"] {
        assert!(!inert_with_output("git commit -m fix", output), "{output:?}");
    }
}

#[test]
fn a_follow_up_with_cut_output_is_not_inert() {
    assert!(inert_with_output("git commit -m fix", "[main 1a2b3c4] fix"));
    for output in ["[main 1a2b3c4] fix\n... 500 more lines", "build step [+4200 chars]", "build [output truncated]"] {
        assert!(!inert_with_output("git commit -m fix", output), "{output:?}");
    }
}

#[test]
fn a_redaction_marker_in_an_ignored_input_key_still_blocks_the_pass() {
    let input = r#"{"command": "cargo test --locked", "description": "deploy [REDACTED:PRIVATE_KEY] notes"}"#;
    let output = "running 2 tests\ntest a ... ok\ntest b ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s";
    let chunk = format!("[command_execution] (completed)\nInput: {input}\nOutput: {output}");
    let judgment = check_evidence::judge_chunk_text(&chunk, "completed", "");
    assert_eq!(judgment.check, CheckRun::Unproven(Unproven::Redacted));
    assert_eq!(judgment.identity, check_evidence::identify("cargo test --locked", ""));
    let failing = "running 1 test\ntest auth ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out";
    let failing_chunk = format!("[command_execution] (failed)\nInput: {input}\nOutput: {failing}");
    assert_eq!(check_evidence::judge_chunk_text(&failing_chunk, "failed", "").check, CheckRun::Failed);
    let complete = check_evidence::judge_complete_run(input, failing, "failed", "", None);
    assert_eq!(complete.check, CheckRun::Failed);
    assert!(!check_evidence::judge_complete_run(input, output, "completed", "", None).inert_follow_up);
}

#[test]
fn terminal_noise_never_hides_a_truncation_marker_or_a_failure_line() {
    let clippy = "cargo clippy --locked --all-targets -- -D warnings";
    let finished = "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.0s";
    for middle in [
        "\x1b[...]",
        "\x1b[output truncated]",
        "\x1b]0;... 500 more lines\x07",
        "\x0cwarning: unused variable",
        "\x1b[1Ewarning: unused variable",
        "\x1b[1Gwarning: unused variable",
        "\x1b[2;1Hwarning: unused variable",
        "\x1bDwarning: unused variable",
        "\x1bMwarning: unused variable",
        "\n\u{200b}warning: unused variable",
        "\u{2028}warning: unused variable",
    ] {
        let output = format!("    Checking demo{middle}\n{finished}");
        assert!(!is_passed(&completed(clippy, &output)), "{middle:?}");
    }
    for middle in ["\x1b[...]", "\x1b[output truncated]", "\x1b]0;... 500 more lines\x07"] {
        assert!(!inert_with_output("git commit -m fix", &format!("[main 1a2b3c4] fix\n{middle}")), "{middle:?}");
    }
}

#[test]
fn ordinary_terminal_decoration_still_passes() {
    let tests_ok = "running 2 tests\ntest a ... ok\ntest b ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s";
    for output in [
        format!("Command exited with code 0.\n\nCommand output:\n\u{feff}{tests_ok}"),
        format!("\x1b[32m{tests_ok}\x1b[0m"),
        format!("\x1b]8;;file:///src/lib.rs\x1b\\lib\x1b]8;;\x1b\\\n{tests_ok}"),
        format!("\x1b]9;4;1;50\x07\r\x1b[K{tests_ok}\x07"),
    ] {
        assert!(is_passed(&completed("cargo test --locked", &output)), "{output:?}");
    }
    assert!(inert_with_output("git diff", "+\u{feff}name,value"));
}

#[test]
fn a_control_character_before_a_failure_line_is_never_a_pass() {
    let clippy = "cargo clippy --locked --all-targets -- -D warnings";
    let finished = "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.0s";
    assert!(is_passed(&completed(clippy, &format!("    Checking demo\n{finished}"))));
    for hidden in ["\x08", "\x00", "\x07", "\u{feff}", "\x0b"] {
        let output = format!("    Checking demo\n{hidden}warning: unused variable\n{finished}");
        assert!(!is_passed(&completed(clippy, &output)), "{hidden:?}");
    }
    let next_line = format!("    Checking demo\x1bEwarning: unused variable\n{finished}");
    assert!(!is_passed(&completed(clippy, &next_line)));
}

#[test]
fn a_fix_is_never_verified_by_a_check_whose_input_was_redacted_or_cut() {
    use std::borrow::Cow;
    use tabularium::resolution::{classify, Resolution, Step};
    use tabularium::stored_verdict::StoredVerdict;
    let target = check_evidence::identify("cargo test --locked", "").unwrap();
    let paths = vec!["src/lib.rs".to_string()];
    let passing = "running 2 tests\ntest a ... ok\ntest b ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s";
    for (input, expected) in [
        (r#"{"command":"cargo test --locked"}"#, Resolution::Verified),
        (r#"{"command":"cargo test --locked","description":"re-run after rotating [REDACTED:API_KEY]"}"#, Resolution::Attempted),
        (r#"{"command":"cargo test --locked","description":"verify [...] handling"}"#, Resolution::Attempted),
    ] {
        let command = check_evidence::parse_command_chunk(&format!("[command_execution] (completed)\nInput: {input}\nOutput: {passing}")).unwrap().command;
        let steps = [
            Step::Edit { paths: &paths, diff: "+x" },
            Step::Command {
                command: &command,
                status: "completed",
                output: passing,
                chunk_text: Cow::Owned(format!("[command_execution] (completed)\nInput: {input}\nOutput: {passing}")),
                workspace_root: "",
                at: "t2",
                seq: 2,
                stored: &StoredVerdict::NONE,
            },
        ];
        assert_eq!(classify(Some(&target), &steps).resolution, expected, "{input}");
    }
}

#[test]
fn a_cut_ignored_input_key_keeps_a_visible_failure_and_the_plain_identity() {
    let input = r#"{"command": "cargo test --locked", "description": "verify [...] truncation marker handling"}"#;
    let failing = "running 1 test\ntest auth ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out";
    let passing = "running 2 tests\ntest a ... ok\ntest b ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s";
    let plain = check_evidence::identify("cargo test --locked", "");
    let failed = check_evidence::judge_complete_run(input, failing, "failed", "", None);
    assert_eq!(failed.check, CheckRun::Failed);
    assert_eq!(failed.identity, plain);
    let failed_chunk = check_evidence::judge_chunk_text(&format!("[command_execution] (failed)\nInput: {input}\nOutput: {failing}"), "failed", "");
    assert_eq!(failed_chunk.check, CheckRun::Failed);
    assert_eq!(failed_chunk.identity, plain);
    let cut_pass = check_evidence::judge_complete_run(input, passing, "completed", "", None);
    assert_eq!(cut_pass.check, CheckRun::Unproven(Unproven::Truncated));
    assert!(!cut_pass.inert_follow_up);
}

#[test]
fn bidirectional_format_characters_never_hide_a_warning_line() {
    let clippy = "cargo clippy --locked --all-targets -- -D warnings";
    let finished = "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.0s";
    for hidden in ["\u{2066}", "\u{2067}", "\u{2068}", "\u{2069}", "\u{061c}"] {
        let output = format!("    Checking demo\n{hidden}warning: unused variable\n{finished}");
        assert!(!is_passed(&completed(clippy, &output)), "{hidden:?}");
    }
}

#[test]
fn a_follow_up_whose_input_key_was_cut_or_redacted_is_not_inert() {
    for description in ["check [...] after edit", "after [REDACTED:API_KEY]"] {
        let chunk = format!("[command_execution] (completed)\nInput: {{\"command\":\"git status\",\"description\":\"{description}\"}}\nOutput: On branch main");
        let command = check_evidence::parse_command_chunk(&chunk).unwrap().command;
        assert!(!check_evidence::is_inert_follow_up(&chunk, &command, "completed"), "{description}");
    }
}
