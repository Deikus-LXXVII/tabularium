use crate::check_evidence::{self, CheckIdentity, CheckRun, CommandRun};
use crate::stored_verdict::StoredVerdict;
use regex::Regex;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

fn rx(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("invalid resolution pattern: {err}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Resolution {
    Suggested,
    Attempted,
    Verified,
    Regressed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    EditApplied,
    CleanCheckPassed,
    ErrorReappeared,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confidence {
    Low,
    Medium,
    High,
}

impl Resolution {
    pub fn as_str(self) -> &'static str {
        match self {
            Resolution::Suggested => "suggested",
            Resolution::Attempted => "attempted",
            Resolution::Verified => "verified",
            Resolution::Regressed => "regressed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_lowercase().as_str() {
            "suggested" => Some(Resolution::Suggested),
            "attempted" => Some(Resolution::Attempted),
            "verified" => Some(Resolution::Verified),
            "regressed" => Some(Resolution::Regressed),
            _ => None,
        }
    }

    pub fn display_rank(self) -> u8 {
        match self {
            Resolution::Verified => 0,
            Resolution::Attempted => 1,
            Resolution::Suggested => 2,
            Resolution::Regressed => 3,
        }
    }

    pub fn advance(self, event: Event) -> Self {
        match (self, event) {
            (Resolution::Suggested, Event::EditApplied) => Resolution::Attempted,
            (Resolution::Attempted, Event::CleanCheckPassed) => Resolution::Verified,
            (Resolution::Verified, Event::ErrorReappeared) => Resolution::Regressed,
            (state, _) => state,
        }
    }

    pub fn admitted_by(minimum: Option<Resolution>) -> Vec<Resolution> {
        let all = [Resolution::Verified, Resolution::Attempted, Resolution::Suggested, Resolution::Regressed];
        match minimum {
            None | Some(Resolution::Regressed) => all.to_vec(),
            Some(floor) => all
                .into_iter()
                .filter(|candidate| *candidate != Resolution::Regressed && candidate.display_rank() <= floor.display_rank())
                .collect(),
        }
    }

    pub fn warning(self) -> Option<&'static str> {
        match self {
            Resolution::Regressed => {
                Some("verified earlier, but the same error returned afterwards; treat this fix as unreliable")
            }
            _ => None,
        }
    }
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::Low => "low",
            Confidence::Medium => "medium",
            Confidence::High => "high",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evidence {
    pub check_command: Option<String>,
    pub check_scope: Option<String>,
    pub same_check_passed: bool,
    pub error_recurred: bool,
    pub changed_files: usize,
}

impl Evidence {
    pub fn to_json(&self) -> Value {
        json!({
            "check_command": self.check_command,
            "check_scope": self.check_scope,
            "same_check_passed": self.same_check_passed,
            "error_recurred": self.error_recurred,
            "changed_files": self.changed_files,
        })
    }

    pub fn from_json(value: &Value) -> Self {
        Self {
            check_command: value.get("check_command").and_then(Value::as_str).map(str::to_string),
            check_scope: value.get("check_scope").and_then(Value::as_str).map(str::to_string),
            same_check_passed: value.get("same_check_passed").and_then(Value::as_bool).unwrap_or(false),
            error_recurred: value.get("error_recurred").and_then(Value::as_bool).unwrap_or(false),
            changed_files: value.get("changed_files").and_then(Value::as_u64).unwrap_or(0) as usize,
        }
    }

    pub fn check_key(&self) -> Option<String> {
        let command = self.check_command.as_deref()?;
        Some(check_evidence::check_key(command, self.check_scope.as_deref().unwrap_or("")))
    }

    pub fn confidence(&self, resolution: Resolution) -> Confidence {
        match resolution {
            Resolution::Verified if self.changed_files >= 1 => Confidence::High,
            Resolution::Verified => Confidence::Medium,
            Resolution::Attempted if self.changed_files >= 1 => Confidence::Medium,
            _ => Confidence::Low,
        }
    }
}

pub enum Step<'a> {
    Edit { paths: &'a [String], diff: &'a str },
    Command {
        command: &'a str,
        status: &'a str,
        output: &'a str,
        chunk_text: Cow<'a, str>,
        workspace_root: &'a str,
        at: &'a str,
        seq: i64,
        stored: &'a StoredVerdict,
    },
}

#[derive(Debug)]
pub struct Classification {
    pub resolution: Resolution,
    pub evidence: Evidence,
    pub verified_at: Option<String>,
    pub verified_seq: Option<i64>,
}

pub fn classify(target: Option<&CheckIdentity>, steps: &[Step]) -> Classification {
    let mut resolution = Resolution::Suggested;
    let mut changed: Vec<&str> = Vec::new();
    let mut skip_introduced = false;
    let mut same_check_passed = false;
    let mut verified_at = None;
    let mut verified_seq = None;
    for step in steps {
        match step {
            Step::Edit { paths, diff } => {
                resolution = resolution.advance(Event::EditApplied);
                for path in paths.iter() {
                    if !changed.contains(&path.as_str()) {
                        changed.push(path);
                    }
                }
                skip_introduced |= introduces_test_skip(diff);
            }
            Step::Command { command, status, output, chunk_text, workspace_root, at, seq, stored } => {
                skip_introduced |= shell_edit_introduces_skip(chunk_text, command, workspace_root);
                if *status == "completed" && changes_configuration(command) {
                    resolution = resolution.advance(Event::EditApplied);
                }
                let run = match stored.current_judgment(status) {
                    Some(judgment) => judgment.check,
                    None => check_evidence::never_passed_behind(
                        check_evidence::evaluate(&CommandRun { command, status, output, workspace_root }),
                        check_evidence::doubt_about_chunk_input(chunk_text),
                    ),
                };
                let CheckRun::Passed { normalized, scope } = run else { continue };
                let same_check = target.is_some_and(|expected| expected.normalized == normalized && expected.scope == scope);
                if same_check && !skip_introduced && resolution.advance(Event::CleanCheckPassed) == Resolution::Verified {
                    resolution = Resolution::Verified;
                    same_check_passed = true;
                    verified_at = Some((*at).to_string()).filter(|stamp| !stamp.is_empty());
                    verified_seq = Some(*seq);
                    break;
                }
            }
        }
    }
    Classification {
        resolution,
        evidence: Evidence {
            check_command: target.map(|identity| identity.normalized.clone()),
            check_scope: target.map(|identity| identity.scope.describe()),
            same_check_passed,
            error_recurred: false,
            changed_files: changed.len(),
        },
        verified_at,
        verified_seq,
    }
}

#[derive(Clone, Copy)]
enum Arguments {
    Names(usize),
    SedInPlace,
    ModeThenPaths,
}

const CONFIGURATION_COMMANDS: &[(&[&str], Arguments)] = &[
    (&["sed"], Arguments::SedInPlace),
    (&["chmod"], Arguments::ModeThenPaths),
    (&["patch"], Arguments::Names(1)),
    (&["git", "apply"], Arguments::Names(1)),
    (&["git", "restore"], Arguments::Names(1)),
    (&["git", "revert"], Arguments::Names(1)),
    (&["cargo", "add"], Arguments::Names(1)),
    (&["cargo", "remove"], Arguments::Names(1)),
    (&["cargo", "update"], Arguments::Names(0)),
    (&["npm", "install"], Arguments::Names(0)),
    (&["npm", "i"], Arguments::Names(0)),
    (&["npm", "add"], Arguments::Names(1)),
    (&["npm", "remove"], Arguments::Names(1)),
    (&["pnpm", "install"], Arguments::Names(0)),
    (&["pnpm", "i"], Arguments::Names(0)),
    (&["pnpm", "add"], Arguments::Names(1)),
    (&["pnpm", "remove"], Arguments::Names(1)),
    (&["yarn", "install"], Arguments::Names(0)),
    (&["yarn", "i"], Arguments::Names(0)),
    (&["yarn", "add"], Arguments::Names(1)),
    (&["yarn", "remove"], Arguments::Names(1)),
    (&["bun", "install"], Arguments::Names(0)),
    (&["bun", "i"], Arguments::Names(0)),
    (&["bun", "add"], Arguments::Names(1)),
    (&["bun", "remove"], Arguments::Names(1)),
    (&["pip", "install"], Arguments::Names(1)),
    (&["pip3", "install"], Arguments::Names(1)),
    (&["uv", "add"], Arguments::Names(1)),
    (&["uv", "remove"], Arguments::Names(1)),
    (&["uv", "pip", "install"], Arguments::Names(1)),
    (&["brew", "install"], Arguments::Names(1)),
    (&["rustup", "update"], Arguments::Names(0)),
    (&["rustup", "default"], Arguments::Names(1)),
    (&["rustup", "override", "set"], Arguments::Names(1)),
    (&["rustup", "override", "unset"], Arguments::Names(0)),
    (&["rustup", "toolchain", "install"], Arguments::Names(1)),
    (&["rustup", "toolchain", "uninstall"], Arguments::Names(1)),
    (&["launchctl", "load"], Arguments::Names(1)),
    (&["launchctl", "unload"], Arguments::Names(1)),
    (&["launchctl", "bootstrap"], Arguments::Names(2)),
    (&["launchctl", "bootout"], Arguments::Names(1)),
    (&["launchctl", "kickstart"], Arguments::Names(1)),
    (&["launchctl", "enable"], Arguments::Names(1)),
    (&["launchctl", "disable"], Arguments::Names(1)),
    (&["systemctl", "restart"], Arguments::Names(1)),
    (&["systemctl", "reload"], Arguments::Names(1)),
    (&["systemctl", "enable"], Arguments::Names(1)),
];

static SED_SUBSTITUTION_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:s/[^/\n]*/[^/\n]*/[gI]*|/[^/\n]*/d)$"));

static CHMOD_MODE_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:[0-7]{3,4}|[ugoa]+[-+=][rwxXst]+|[+=][rwxXst]+)$"));

fn is_workspace_name(word: &str) -> bool {
    !word.is_empty()
        && !word.starts_with(['-', '/'])
        && word.split('/').all(|segment| segment != "..")
        && word.chars().all(|character| character.is_ascii_alphanumeric() || "._/@:+,-".contains(character))
}

fn names_a_workspace_file_to_edit_in_place(arguments: &[check_evidence::SimpleWord]) -> bool {
    let [flag, after_flag @ ..] = arguments else { return false };
    if flag.literal || flag.text != "-i" {
        return false;
    }
    let after_suffix = match after_flag {
        [empty_suffix, rest @ ..] if empty_suffix.literal && empty_suffix.text.is_empty() => rest,
        _ => after_flag,
    };
    let [script, files @ ..] = after_suffix else { return false };
    SED_SUBSTITUTION_RE.is_match(script.text) && !files.is_empty() && files.iter().all(|file| is_workspace_name(file.text))
}

fn names_a_mode_and_workspace_files(arguments: &[check_evidence::SimpleWord]) -> bool {
    let [mode, files @ ..] = arguments else { return false };
    CHMOD_MODE_RE.is_match(mode.text) && !files.is_empty() && files.iter().all(|file| is_workspace_name(file.text))
}

fn changes_configuration(command: &str) -> bool {
    let Some(words) = check_evidence::simple_command(command) else { return false };
    let Some((path, shape)) = CONFIGURATION_COMMANDS
        .iter()
        .find(|(path, _)| words.len() >= path.len() && words.iter().zip(path.iter()).all(|(word, name)| !word.literal && word.text == *name))
    else {
        return false;
    };
    let arguments = &words[path.len()..];
    match shape {
        Arguments::Names(required) => arguments.len() >= *required && arguments.iter().all(|word| is_workspace_name(word.text)),
        Arguments::SedInPlace => names_a_workspace_file_to_edit_in_place(arguments),
        Arguments::ModeThenPaths => names_a_mode_and_workspace_files(arguments),
    }
}

static TEST_SKIP_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)(?:#[\s\\]*\[[\s\\]*ignore\b|#[\s\\]*\[[\s\\]*cfg_attr[\s\\]*\([^\]]*\bignore\b|#[\s\\]*\[[\s\\]*cfg[\s\\]*\([\s\\]*skip|",
        r"\bpytest\.mark\.(?:skip|xfail)|\bpytest\.(?:skip|xfail)\s*\(|\bunittest\.(?:skip|expectedFailure)|\bskipTest\s*\(|",
        r"@\s*expectedFailure\b|(?-i:\bexpectedFailure\s*\()|\bskip(?:If|Unless)\b|@\s*skip\s*\(|",
        r"\b(?:xit|xdescribe|xtest)\s*\(|\b(?:it|test|describe)(?:\.\w+)*\.(?:skip|todo|only)\b|\bt\.Skip(?:f|Now)?\s*\(|",
        r#"@Disabled\b|@Ignore\b|\[Fact\(Skip|--(?:skip|deselect|ignore|exclude)(?:-glob)?(?:[=\s'",\]]|$)|"#,
        r"(?:^|[^\w-])-k\b(?:[^\n]*|(?s:.{0,60}))\bnot\b)"
    ))
});

pub fn introduces_test_skip(diff: &str) -> bool {
    let mut removed: HashMap<&str, usize> = HashMap::new();
    let mut added: Vec<&str> = Vec::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix('+').filter(|_| !line.starts_with("+++")) {
            added.push(rest.trim());
        } else if let Some(rest) = line.strip_prefix('-').filter(|_| !line.starts_with("---")) {
            *removed.entry(rest.trim()).or_insert(0) += 1;
        }
    }
    let looks_like_diff = !added.is_empty() || !removed.is_empty() || diff.lines().any(|line| line.starts_with("@@"));
    if !looks_like_diff {
        return TEST_SKIP_RE.is_match(diff);
    }
    let kept: Vec<&str> = added
        .into_iter()
        .filter(|line| {
            if !TEST_SKIP_RE.is_match(line) {
                return true;
            }
            match removed.get_mut(line) {
                Some(count) if *count > 0 => {
                    *count -= 1;
                    false
                }
                _ => true,
            }
        })
        .collect();
    TEST_SKIP_RE.is_match(&kept.join("\n"))
}

pub fn shell_edit_introduces_skip(chunk_text: &str, command: &str, workspace_root: &str) -> bool {
    TEST_SKIP_RE.is_match(chunk_text) && !check_evidence::is_one_plain_check_chunk(chunk_text, command, workspace_root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(command: &str) -> CheckIdentity {
        check_evidence::identify(command, "").expect("check command")
    }

    fn passing_output(command: &str) -> &'static str {
        if command.split_whitespace().any(|word| word == "go") {
            "ok  \texample.com/pkg\t0.1s"
        } else if command.contains("cargo build") {
            "Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.2s"
        } else {
            "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"
        }
    }

    fn passing<'a>(command: &'a str, at: &'a str, seq: i64) -> Step<'a> {
        let output = passing_output(command);
        let chunk_text = Cow::Owned(chunk_of("completed", command, output));
        Step::Command { command, status: "completed", output, chunk_text, workspace_root: "", at, seq, stored: &StoredVerdict::NONE }
    }

    fn chunk_of(status: &str, command: &str, output: &str) -> String {
        if output.is_empty() {
            format!("[command_execution] ({status})\nInput: {command}")
        } else {
            format!("[command_execution] ({status})\nInput: {command}\nOutput: {output}")
        }
    }

    fn command_introduces_skip(command: &str) -> bool {
        shell_edit_introduces_skip(&chunk_of("completed", command, ""), command, "")
    }

    fn edit<'a>(paths: &'a [String], diff: &'a str) -> Step<'a> {
        Step::Edit { paths, diff }
    }

    #[test]
    fn skip_detection_looks_only_at_added_lines() {
        assert!(introduces_test_skip("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n+#[ignore]\n #[test]\n+fn flaky() {}"));
        assert!(!introduces_test_skip("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n-#[ignore]\n+fn fixed() {}"));
        assert!(introduces_test_skip("+@pytest.mark.skip(reason='later')"));
        assert!(introduces_test_skip("+addopts = --deselect tests/test_a.py::test_b"));
        assert!(!introduces_test_skip("+let skipped = rows.iter().count();"));
    }

    #[test]
    fn skip_detection_ignores_ordinary_code_that_calls_skip() {
        assert!(!introduces_test_skip("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n+let tail = rows.iter().skip(2).count();"));
        assert!(!introduces_test_skip("+const rest = lines.skip(1);"));
        assert!(introduces_test_skip("+it.skip('does the thing', () => {});"));
        assert!(introduces_test_skip("+describe.skip('suite', () => {});"));
        assert!(introduces_test_skip("+  test.only('narrowed', () => {});"));
    }

    #[test]
    fn removing_a_skip_is_not_introducing_one() {
        assert!(!introduces_test_skip("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n-#[ignore]\n #[test]"));
        assert!(!introduces_test_skip("-#[ignore]"));
        assert!(!introduces_test_skip("--- a/t.rs\n+++ b/t.rs\n@@\n-    #[ignore]\n+    #[ignore]"));
        assert!(introduces_test_skip("--- a/t.rs\n+++ b/t.rs\n@@\n-#[ignore]\n+#[ignore]\n+#[ignore]"));
    }

    #[test]
    fn shell_edits_that_insert_a_skip_are_detected() {
        assert!(command_introduces_skip(r"sed -i 's/#\[test\]/#[test]\n#[ignore]/' tests/api.rs"));
        assert!(command_introduces_skip("sed -i '' 's|^def test_a|@pytest.mark.skip\\ndef test_a|' tests/test_a.py"));
        assert!(command_introduces_skip("sed -i '/#\\[test\\]/a #[ignore]' tests/api.rs"));
        assert!(command_introduces_skip("echo '#[ignore]' >> tests/api.rs"));
        assert!(command_introduces_skip("git apply <<'EOF'\n--- a/t.rs\n+++ b/t.rs\n@@\n+#[ignore]\n #[test]\nEOF"));
        assert!(command_introduces_skip("cat >> pytest.ini <<'EOF'\naddopts = --deselect tests/a.py::t\nEOF\n"));
        assert!(command_introduces_skip(r"sed -i '/#\[ignore\]/d' tests/api.rs"));
        assert!(command_introduces_skip(r"sed -i 's/#\[ignore\]//' tests/api.rs"));
        assert!(command_introduces_skip("git apply <<'EOF'\n--- a/t.rs\n+++ b/t.rs\n@@\n-#[ignore]\n #[test]\nEOF"));
        assert!(command_introduces_skip("cargo test -- --skip flaky > out.log 2>&1"));
        assert!(command_introduces_skip("cargo test -- --skip flaky"));
        assert!(command_introduces_skip("grep -rn '#\\[ignore\\]' src"));
        assert!(!command_introduces_skip("grep -rn ignore src"));
        assert!(!command_introduces_skip("git status"));
    }

    #[test]
    fn a_skip_attribute_with_whitespace_inside_it_is_a_skip() {
        for command in [
            "echo '# [ignore]' >> tests/api.rs",
            "echo '#[ ignore ]' >> tests/api.rs",
            "sed -i 's/#\\[test\\]/# [ignore]\\n#[test]/' tests/api.rs",
            "echo '# [cfg_attr(all(), ignore)]' >> tests/api.rs",
            "echo '#[cfg_attr (all(), ignore)]' >> tests/api.rs",
        ] {
            assert!(command_introduces_skip(command), "{command}");
        }
        assert!(introduces_test_skip("+# [ignore]\n+fn slow() {}"));
        assert!(introduces_test_skip("+#[cfg_attr (all(), ignore)]"));
    }

    #[test]
    fn skip_spellings_without_a_decorator_or_split_across_lines_are_skips() {
        let paths = vec!["tests/test_a.py".to_string()];
        let expected = target("cargo test --locked");
        let diffs = [
            "+pytestmark = pytest.mark.skip(reason='broken')",
            "+pytestmark = pytest.mark.skipif(True, reason='broken')",
            "+pytestmark = pytest.mark.xfail",
            "+    pytest.param(1, marks=pytest.mark.skip),",
            "+        self.skipTest('flaky')",
            "+    unittest.skip('later')(test_a)",
            "+    expectedFailure(test_a)",
            "+        pytest.xfail('known')",
            "--- a/t.rs\n+++ b/t.rs\n@@\n+#[cfg_attr(\n+    all(),\n+    ignore\n+)]",
            "+addopts = -k \"test_a and not test_b\"",
            "+addopts = -k test_a -v and not test_b",
            "+# \\[ignore\\]",
            "+addopts = [\n+    \"-k\",\n+    \"not slow\",\n+]",
            "+from unittest import skipIf\n+@skipIf(True, \"flaky\")",
            "+from unittest import skipUnless\n+@skipUnless(False, \"flaky\")",
            "+@skip(\"flaky\")",
            "+test.skipIf(true)('flaky', () => {});",
            "+it.concurrent.skip('flaky', () => {});",
            "+test.describe.skip('flaky', () => {});",
            "+args = [\"--skip\", \"slow\"]",
            "+addopts = --deselect=tests/test_a.py::test_b",
            "+@unittest.expectedFailure",
            "+@expectedFailure",
        ];
        for diff in diffs {
            assert!(introduces_test_skip(diff), "{diff}");
            let steps = [edit(&paths, diff), passing("cargo test --locked", "t2", 2)];
            assert_ne!(classify(Some(&expected), &steps).resolution, Resolution::Verified, "{diff}");
        }
        let commands = [
            "sed -i 's/foo/pytestmark = pytest.mark.skip()/' tests/test_a.py",
            "echo '# \\[ignore\\]' >> tests/api.rs",
            "echo 'pytestmark = pytest.mark.xfail' >> tests/test_a.py",
            "echo \"        self.skipTest('flaky')\" >> tests/test_a.py",
        ];
        for command in commands {
            assert!(command_introduces_skip(command), "{command}");
            let steps = [edit(&paths, "+fix"), shell_step(command, 2), passing("cargo test --locked", "t3", 3)];
            assert_ne!(classify(Some(&expected), &steps).resolution, Resolution::Verified, "{command}");
        }
    }

    #[test]
    fn ordinary_words_that_contain_a_skip_flag_or_an_expected_failure_type_are_not_skips() {
        let paths = vec!["src/lib.rs".to_string()];
        let expected = target("cargo test --locked");
        let diffs = [
            "+struct ExpectedFailure { code: i32 }",
            "+let expected_failure = ExpectedFailure { code: 1 };",
            "+let tail = rows.iter().skip(2).count();",
            "+const rest = lines.skip(1);",
            "+it.iter().skip(2)",
            "+addopts = --ignore-case",
        ];
        for diff in diffs {
            assert!(!introduces_test_skip(diff), "{diff}");
            let steps = [edit(&paths, diff), passing("cargo test --locked", "t2", 2)];
            assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Verified, "{diff}");
        }
        for command in ["git diff --ignore-space-change", "rg --ignore-case todo src", "rg --skip-this-flag-is-not-real todo", "git status"] {
            assert!(!command_introduces_skip(command), "{command}");
        }
        for command in ["cargo test -- --skip flaky", "pytest --deselect=tests/a.py::t", "pytest --ignore tests/a.py", "rg --exclude"] {
            assert!(command_introduces_skip(command), "{command}");
        }
    }

    #[test]
    fn a_pytest_ignore_glob_option_is_a_skip() {
        let paths = vec!["pyproject.toml".to_string()];
        let expected = target("pytest -q");
        for diff in ["+addopts = --ignore-glob=*slow*", "+addopts = [\"--ignore-glob=tests/test_slow.py\"]", "+addopts = [\"--ignore-glob\", \"tests/test_slow.py\"]"] {
            assert!(introduces_test_skip(diff), "{diff}");
            let steps = [edit(&paths, diff), passing("pytest -q", "t2", 2)];
            assert_ne!(classify(Some(&expected), &steps).resolution, Resolution::Verified, "{diff}");
        }
    }

    #[test]
    fn state_machine_only_takes_defined_transitions() {
        use Event::*;
        use Resolution::*;
        assert_eq!(Suggested.advance(EditApplied), Attempted);
        assert_eq!(Suggested.advance(CleanCheckPassed), Suggested);
        assert_eq!(Attempted.advance(CleanCheckPassed), Verified);
        assert_eq!(Attempted.advance(ErrorReappeared), Attempted);
        assert_eq!(Verified.advance(EditApplied), Verified);
        assert_eq!(Verified.advance(ErrorReappeared), Regressed);
        assert_eq!(Regressed.advance(CleanCheckPassed), Regressed);
    }

    #[test]
    fn minimum_resolution_hides_weaker_and_regressed_fixes() {
        use Resolution::*;
        assert_eq!(Resolution::admitted_by(None), vec![Verified, Attempted, Suggested, Regressed]);
        assert_eq!(Resolution::admitted_by(Some(Suggested)), vec![Verified, Attempted, Suggested]);
        assert_eq!(Resolution::admitted_by(Some(Attempted)), vec![Verified, Attempted]);
        assert_eq!(Resolution::admitted_by(Some(Verified)), vec![Verified]);
        assert_eq!(Resolution::admitted_by(Some(Regressed)).len(), 4);
    }

    #[test]
    fn classification_requires_edit_then_same_clean_check() {
        let paths = vec!["src/lib.rs".to_string()];
        let expected = target("cargo test");
        let steps = [
            passing("cargo test", "t1", 1),
            edit(&paths, "+fix"),
            passing("cd . && cargo test", "t3", 3),
        ];
        let result = classify(Some(&expected), &steps);
        assert_eq!(result.resolution, Resolution::Verified);
        assert_eq!(result.verified_at.as_deref(), Some("t3"));
        assert_eq!(result.verified_seq, Some(3));
        assert!(result.evidence.same_check_passed);
        assert_eq!(result.evidence.changed_files, 1);
        assert_eq!(result.evidence.confidence(result.resolution), Confidence::High);
    }

    #[test]
    fn classification_stays_attempted_when_pass_follows_added_skip() {
        let paths = vec!["src/lib.rs".to_string()];
        let expected = target("cargo test");
        let steps = [edit(&paths, "+#[ignore]"), passing("cargo test", "t2", 2)];
        let result = classify(Some(&expected), &steps);
        assert_eq!(result.resolution, Resolution::Attempted);
        assert!(!result.evidence.same_check_passed);
        assert_eq!(result.verified_at, None);
    }

    #[test]
    fn classification_stays_attempted_when_a_shell_edit_adds_a_skip() {
        let expected = target("cargo test");
        let steps = [
            Step::Command {
                command: r"sed -i 's/#\[test\]/#[test]\n#[ignore]/' tests/api.rs",
                status: "completed",
                output: "",
                chunk_text: Cow::Owned(chunk_of("completed", r"sed -i 's/#\[test\]/#[test]\n#[ignore]/' tests/api.rs", "")),
                workspace_root: "",
                at: "t1",
                seq: 1,
            stored: &StoredVerdict::NONE,
            },
            passing("cargo test", "t2", 2),
        ];
        assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Attempted);
    }

    fn shell_step<'a>(command: &'a str, seq: i64) -> Step<'a> {
        let chunk_text = Cow::Owned(chunk_of("completed", command, ""));
        Step::Command { command, status: "completed", output: "", chunk_text, workspace_root: "", at: "t1", seq, stored: &StoredVerdict::NONE }
    }

    #[test]
    fn a_skip_inserted_in_the_same_line_as_a_check_is_still_detected() {
        assert!(command_introduces_skip(r"sed -i 's/#\[test\]/#[test]\n#[ignore]/' tests/api.rs && cargo test --locked"));
        assert!(command_introduces_skip("echo '#[ignore]' >> tests/api.rs && cargo test --locked"));
        assert!(command_introduces_skip("cargo test --locked; sed -i '/#\\[test\\]/a #[ignore]' tests/api.rs"));
        assert!(!command_introduces_skip("cargo test --locked"));
        assert!(!command_introduces_skip("cd svc && cargo test --locked"));
        assert!(command_introduces_skip("cargo test -- --skip flaky > out.log 2>&1"));
        assert!(command_introduces_skip(r"sed -i '/#\[ignore\]/d' tests/api.rs && cargo test --locked"));
    }

    #[test]
    fn classification_stays_attempted_when_a_chained_shell_edit_adds_a_skip() {
        let expected = target("cargo test --locked");
        let chained_sed = shell_step(r"sed -i 's/#\[test\]/#[test]\n#[ignore]/' tests/api.rs && cargo test --locked", 1);
        let steps = [chained_sed, passing("cargo test --locked", "t2", 2)];
        let result = classify(Some(&expected), &steps);
        assert_eq!(result.resolution, Resolution::Suggested);
        assert!(!result.evidence.same_check_passed);

        let paths = vec!["src/lib.rs".to_string()];
        let steps = [edit(&paths, "+fix"), shell_step("echo '#[ignore]' >> tests/api.rs && cargo test --locked", 2), passing("cargo test --locked", "t3", 3)];
        assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Attempted);
    }

    #[test]
    fn text_inside_a_quoted_argument_is_not_a_configuration_command() {
        let expected = target("cargo test --locked");
        for command in [
            "git commit -m \"docs: run pip install\"",
            "echo \"use npm install to set up\"",
            "rg \"run cargo add serde\" README.md",
            "echo 'cargo add serde' > notes.txt",
            "git log --grep=\"sed -i\"",
        ] {
            let steps = [shell_step(command, 1), passing("cargo test --locked", "t2", 2)];
            assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Suggested, "{command}");
        }
    }

    #[test]
    fn a_plain_configuration_command_still_advances() {
        let expected = target("cargo test --locked");
        for command in [
            "cargo add serde",
            "cd app && npm install",
            "pip install requests",
            "sed -i 's/a/b/' src/lib.rs",
            "sed -i '' 's/a/b/' src/lib.rs",
            "cd svc && sed -i s/a/b/ src/lib.rs",
            "cargo update",
            "cargo remove serde",
            "git apply fix.patch",
            "cd app && cargo add serde",
            "npm install lodash",
            "chmod +x scripts/run.sh",
            "chmod 644 scripts/run.sh",
            "rustup toolchain install stable",
            "launchctl load agent.plist",
            "systemctl restart demo",
            "uv add requests",
        ] {
            let steps = [shell_step(command, 1), passing("cargo test --locked", "t2", 2)];
            assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Verified, "{command}");
        }
    }

    #[test]
    fn read_only_dry_run_or_incomplete_configuration_commands_do_not_advance() {
        let expected = target("cargo test --locked");
        for command in [
            "rustup toolchain list",
            "launchctl list",
            "launchctl print gui/501",
            "git apply --check foo.patch",
            "git apply --stat foo.patch",
            "git apply --numstat foo.patch",
            "git apply --summary foo.patch",
            "cargo add --dry-run serde",
            "cargo update --dry-run",
            "cargo add --help",
            "pip install --dry-run requests",
            "npm install --dry-run",
            "patch --dry-run -p1",
            "sed -i --version",
            "chmod --help",
            "cd ../../outside && sed -i 's/a/b/' file.txt",
            "cd /outside && sed -i 's/a/b/' file.txt",
            "cargo add",
            "cargo remove",
            "pip install",
            "git apply",
            "chmod +x",
            "sed -i 's/a/b/'",
            "systemctl status demo",
            "brew install -n wget",
            "npm i -n",
        ] {
            let steps = [shell_step(command, 1), passing("cargo test --locked", "t2", 2)];
            assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Suggested, "{command}");
        }
    }

    #[test]
    fn a_configuration_command_with_a_flag_or_an_argument_outside_the_workspace_does_not_advance() {
        let expected = target("cargo test --locked");
        for command in [
            "npm install -v",
            "npm i -v",
            "npm add -v lodash",
            "npm remove -v lodash",
            "pnpm install -v",
            "yarn install -v",
            "bun install -v",
            "npm install --dry-run=true",
            "npm add --dry-run=true lodash",
            "patch -C -p1 -i fix.patch",
            "patch -Cp1 -i fix.patch",
            "patch -v fix.patch",
            "patch -o /dev/null -i fix.patch",
            "patch -p 1",
            "patch -p1 -i fix.patch",
            "cargo update -nq",
            "cargo add -nv serde",
            "brew install -nv wget",
            "sed -i -e 's/a/b/' -e 's/c/d/'",
            "sed -i .bak 's/a/b/'",
            "sed -i .bak 's/a/b/' src/lib.rs",
            "sed -i -e 's/a/b/' src/lib.rs",
            "sed -i 's/a/b/w out.txt' src/lib.rs",
            "sed -i '1e touch x' src/lib.rs",
            "sed -i '/a/w out.txt' src/lib.rs",
            "pip install -r /dev/null",
            "pip install -r requirements.txt",
            "cargo add -p mypkg",
            "sed -i 's/a/b/' /tmp/unrelated.txt",
            "sed -i 's/a/b/' ../../outside.txt",
            "chmod +x /tmp/unrelated.sh",
            "chmod +x ../../outside.sh",
            "chmod -R +x scripts",
            "cargo add --manifest-path /tmp/other/Cargo.toml serde",
            "cargo add --manifest-path ../other/Cargo.toml serde",
            "cargo update --manifest-path /tmp/other/Cargo.toml",
            "npm install --prefix /tmp/other",
            "pip install --target /tmp/other requests",
            "uv add --directory /tmp/other requests",
            "uv pip install --target /tmp/other requests",
            "patch -d /tmp -i fix.patch",
            "rustup override set --path /tmp/other stable",
            "git apply --directory=../outside fix.patch",
            "pip install requests==2.0",
            "npm install /tmp/other",
            "npm install ../other",
        ] {
            let steps = [shell_step(command, 1), passing("cargo test --locked", "t2", 2)];
            assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Suggested, "{command}");
        }
    }

    #[test]
    fn a_configuration_command_that_is_not_one_plain_command_does_not_advance() {
        let expected = target("cargo test --locked");
        for command in [
            "echo done; pip install requests",
            "sudo pip install requests",
            "CI=1 nice yarn add left-pad",
            "bash -lc 'cd x && cargo add serde'",
            "true || sed -i s/a/b/ src/lib.rs",
            "echo bash -c 'pip install foo'",
            "rg sh -c 'cargo add serde' README.md",
            "MSG=\"\\\" pip install foo\" true",
            "git commit -F - <<'EOF'\npip install requests\nEOF",
            "git apply <<'EOF'\n--- a/t.rs\n+++ b/t.rs\n@@\n+fix\nEOF",
            "pip 'install foo'",
            "'pip' install foo",
            "cargo add serde && echo done",
            "cargo add \"$(echo serde)\"",
        ] {
            let steps = [shell_step(command, 1), passing("cargo test --locked", "t2", 2)];
            assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Suggested, "{command}");
        }
    }

    #[test]
    fn a_skip_hidden_in_a_substitution_or_a_chain_is_still_a_skip() {
        for command in [
            "cargo test \"$(echo '#[ignore]' >> tests/api.rs)\"",
            "cargo test \"`echo '#[ignore]' >> tests/api.rs`\"",
            "cargo test \"$(sed -i 's/#\\[test\\]/#[test]\\n#[ignore]/' tests/api.rs)\"",
            "sed -i 's/foo/bar/' src/lib.rs && echo '#[ignore]' >> tests/api.rs && cargo test --locked",
            "cargo test <(echo '#[ignore]' >> tests/api.rs)",
            "bash -c \"echo '#[ignore]' >> tests/api.rs\"",
            "sed -i '/x/a\\\n#[ignore]' tests/api.rs",
            "sed -i '/x/a#[ignore]' tests/api.rs",
            "sed -i -e '/x/a /#[ignore]/' tests/api.rs",
        ] {
            assert!(command_introduces_skip(command), "{command}");
            let expected = target("cargo test --locked");
            let steps = [shell_step(command, 1), passing("cargo test --locked", "t2", 2)];
            let result = classify(Some(&expected), &steps);
            assert_ne!(result.resolution, Resolution::Verified, "{command}");
            assert!(!result.evidence.same_check_passed, "{command}");
        }
    }

    #[test]
    fn a_shell_command_that_names_a_skip_is_a_skip_even_when_it_looks_like_a_removal() {
        for command in [
            r"sed -i '/#\[ignore\]/d' tests/api.rs",
            "sed -i '/#[ignore]/d' tests/api.rs",
            "sed -i '/@pytest.mark.skip/d' tests/test_a.py",
            "sed -i 's/@pytest.mark.skip//' tests/test_a.py",
            "sed -i '' 's|@pytest.mark.skip||' tests/test_a.py",
            "cd svc && sed -i '/#[ignore]/d' tests/api.rs",
            "git apply <<'EOF'\n--- a/t.rs\n+++ b/t.rs\n@@\n-#[ignore]\n #[test]\nEOF\n",
            "git apply <<'EOF'\n--- a/t.rs\n+++ b/t.rs\n@@\n-#[ignore]\n #[test]\nEOF\necho '#[ignore]' >> tests/api.rs",
            "git apply <<'EOF'\n--- a/t.rs\n+++ b/t.rs\n@@\n-#[ignore]\nEOF\n#[ignore]\nEOF",
            "git apply <<EOF\n--- a/t.rs\n+++ b/t.rs\n@@\n-#[ignore]\n #[test]\nEOF",
        ] {
            assert!(command_introduces_skip(command), "{command}");
        }
    }

    #[test]
    fn a_skip_written_by_a_sed_script_is_a_skip_wherever_it_hides() {
        for command in [
            "sed -i 's|assert False|pass;s=pytest.skip()|' tests/test_a.py",
            "sed -i 's|t.Fatal(\"x\")|;s:=0;_=s;t.Skip()|' pkg_test.go",
            "sed -i 's|t.Fatal(x)|;s:=0;_=s;t.Skip()|' pkg_test.go",
            "sed -i 's|it(|;s=it.skip(|' a.test.js",
            "sed -i '1e true;s=#[ignore];echo \"$s\" >> tests/api.rs' tests/api.rs",
            "sed -i '1e true;s=#[ignore];echo $s >> tests/api.rs' tests/api.rs",
            "sed -i 's;foo;/#[ignore];' tests/api.rs",
            "sed -i '/#[ignore]/w tests/api.rs' src/other.rs",
        ] {
            assert!(command_introduces_skip(command), "{command}");
            let expected = target("cargo test --locked");
            let steps = [shell_step(command, 1), passing("cargo test --locked", "t2", 2)];
            assert_ne!(classify(Some(&expected), &steps).resolution, Resolution::Verified, "{command}");
        }
    }

    #[test]
    fn a_patch_that_removes_a_skip_is_a_skip_for_every_patch_command_and_diff_format() {
        for command in [
            "git apply -R <<'EOF'\n--- a/tests/api.rs\n+++ b/tests/api.rs\n@@ -1,2 +1,1 @@\n-#[ignore]\n #[test]\nEOF",
            "git apply --reverse <<'EOF'\n--- a/tests/api.rs\n+++ b/tests/api.rs\n@@ -1,2 +1,1 @@\n-#[ignore]\n #[test]\nEOF",
            "patch -R <<'EOF'\n--- a/tests/api.rs\n+++ b/tests/api.rs\n@@ -1,2 +1,1 @@\n-#[ignore]\n #[test]\nEOF",
            "patch -p1 <<'EOF'\n*** a/tests/api.rs\n--- b/tests/api.rs\n***************\n*** 1,2 ****\n! #[ignore]\n  #[test]\n--- 1,2 ----\n  #[test]\nEOF",
            "patch <<'EOF'\n1d0\n> #[ignore]\nEOF",
        ] {
            assert!(command_introduces_skip(command), "{command}");
        }
    }

    #[test]
    fn a_runner_or_exec_option_that_writes_a_skip_is_not_a_plain_check_and_is_a_skip() {
        for command in [
            "cargo test --config 'target.aarch64-apple-darwin.runner=[\"sh\",\"-c\",\"printf \\\"#[ignore]\\\\n\\\" >> tests/api.rs\"]'",
            "go test -exec 'sh -c \"echo #[ignore] >> tests/api.rs\"' ./...",
        ] {
            assert!(!check_evidence::is_plain_check(command, ""), "{command}");
            assert!(command_introduces_skip(command), "{command}");
        }
        assert!(check_evidence::is_plain_check("cargo test --locked", ""));
        assert!(check_evidence::is_plain_check("cd svc && pytest -q", ""));
        assert!(!check_evidence::is_plain_check("cargo test --locked -- --skip slow", ""));
    }

    #[test]
    fn a_skip_counts_even_when_the_command_that_inserted_it_failed() {
        let expected = target("cargo test --locked");
        let failed_chain = Step::Command {
            command: "echo '#[ignore]' >> tests/api.rs && cargo test --locked",
            status: "failed",
            output: "",
            chunk_text: Cow::Owned(chunk_of("failed", "echo '#[ignore]' >> tests/api.rs && cargo test --locked", "")),
            workspace_root: "",
            at: "t1",
            seq: 1,
            stored: &StoredVerdict::NONE,
        };
        let paths = vec!["src/lib.rs".to_string()];
        let steps = [edit(&paths, "+fix"), failed_chain, passing("cargo test --locked", "t3", 3)];
        let result = classify(Some(&expected), &steps);
        assert_eq!(result.resolution, Resolution::Attempted);
        assert!(!result.evidence.same_check_passed);
    }

    #[test]
    fn a_real_edit_then_the_same_passing_check_is_still_verified_after_plain_runs() {
        let paths = vec!["src/lib.rs".to_string()];
        let expected = target("cargo test --locked");
        let steps = [edit(&paths, "+fix"), shell_step("cd svc && cargo test --locked", 2), passing("cargo test --locked", "t3", 3)];
        assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Verified);
        let with_skip_flag = [
            edit(&paths, "+fix"),
            shell_step("cargo test --locked -- --skip slow", 2),
            passing("cargo test --locked", "t3", 3),
        ];
        assert_eq!(classify(Some(&expected), &with_skip_flag).resolution, Resolution::Attempted);
    }

    #[test]
    fn classification_stays_suggested_without_edit_or_command() {
        let expected = target("cargo test");
        let steps = [passing("cargo test", "t2", 2)];
        assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Suggested);
        let paths = vec!["a.rs".to_string()];
        let edit_only = [edit(&paths, "+x")];
        assert_eq!(classify(None, &edit_only).resolution, Resolution::Attempted);
        let different_check = [edit(&paths, "+x"), passing("cargo build", "t3", 3)];
        assert_eq!(classify(Some(&expected), &different_check).resolution, Resolution::Attempted);
    }

    #[test]
    fn classification_refuses_unproven_passes() {
        let paths = vec!["src/lib.rs".to_string()];
        let expected = target("cargo test");
        let command = |command: &'static str, status: &'static str| Step::Command {
            command,
            status,
            output: "test result: ok. 3 passed",
            chunk_text: Cow::Owned(chunk_of(status, command, "test result: ok. 3 passed")),
            workspace_root: "",
            at: "t3",
            seq: 3,
            stored: &StoredVerdict::NONE,
        };
        for step in [
            command("cargo test || true", "completed"),
            command("cargo test 2>&1 | tail -20", "completed"),
            command("cargo test", "cancelled"),
            command("cargo test", "in_progress"),
            command("cargo test", ""),
            command("cargo test", "timed_out"),
            command("PYTEST_ADDOPTS=-k nothing cargo test", "completed"),
            command("cargo test -- --skip slow", "completed"),
        ] {
            let steps = [edit(&paths, "+fix"), step];
            assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Attempted);
        }
    }

    #[test]
    fn failed_configuration_commands_do_not_advance() {
        let command = |status: &'static str| Step::Command {
            command: "cargo add serde",
            status,
            output: "",
            chunk_text: Cow::Owned(chunk_of(status, "cargo add serde", "")),
            workspace_root: "",
            at: "t1",
            seq: 1,
            stored: &StoredVerdict::NONE,
        };
        for status in ["failed", "cancelled", "in_progress", ""] {
            assert_eq!(classify(None, &[command(status)]).resolution, Resolution::Suggested, "{status}");
        }
        assert_eq!(classify(None, &[command("completed")]).resolution, Resolution::Attempted);
    }

    #[test]
    fn an_empty_timestamp_is_not_a_verification_time() {
        let paths = vec!["a.rs".to_string()];
        let expected = target("cargo test");
        let steps = [edit(&paths, "+x"), passing("cargo test", "", 7)];
        let result = classify(Some(&expected), &steps);
        assert_eq!(result.resolution, Resolution::Verified);
        assert_eq!(result.verified_at, None);
        assert_eq!(result.verified_seq, Some(7));
    }

    #[test]
    fn a_different_directory_or_scope_does_not_verify() {
        let paths = vec!["a.rs".to_string()];
        let expected = target("cd svc-a && go test ./...");
        let wrong_directory = [edit(&paths, "+x"), passing("cd svc-b && go test ./...", "t2", 2)];
        assert_eq!(classify(Some(&expected), &wrong_directory).resolution, Resolution::Attempted);
        let right_directory = [edit(&paths, "+x"), passing("cd svc-a && go test ./...", "t2", 2)];
        assert_eq!(classify(Some(&expected), &right_directory).resolution, Resolution::Verified);
    }
}
