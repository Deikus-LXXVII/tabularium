use crate::check_evidence::{self, CheckIdentity, CheckRun, CommandRun};
use regex::Regex;
use serde_json::{json, Value};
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
    Command { command: &'a str, status: &'a str, output: &'a str, workspace_root: &'a str, at: &'a str, seq: i64 },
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
            Step::Command { command, status, output, workspace_root, at, seq } => {
                let completed = *status == "completed";
                if completed {
                    let inserts_skip = shell_edit_introduces_skip(command);
                    skip_introduced |= inserts_skip;
                    if inserts_skip || changes_configuration(command) {
                        resolution = resolution.advance(Event::EditApplied);
                    }
                }
                let run = check_evidence::evaluate(&CommandRun { command, status, output, workspace_root });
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

static CONFIG_COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)^(?:sed\s+-i|git\s+(?:apply|restore|revert)|patch\s+-|cargo\s+(?:add|remove|update)\s|",
        r"(?:npm|pnpm|yarn|bun)\s+(?:install|add|remove|i)\b|pip3?\s+install|uv\s+(?:add|remove|pip\s+install)|",
        r"brew\s+install|rustup\s+(?:update|toolchain|default|override)|chmod\s|launchctl\s|",
        r"systemctl\s+(?:restart|reload|enable))"
    ))
});

fn changes_configuration(command: &str) -> bool {
    check_evidence::invocations(command).iter().any(|invocation| CONFIG_COMMAND_RE.is_match(invocation))
}

static TEST_SKIP_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)(?:#\[\s*ignore\b|#\[\s*cfg_attr\([^\]]*\bignore\b|#\[\s*cfg\s*\(\s*skip|@pytest\.mark\.(?:skip|xfail)|",
        r"\bpytest\.(?:skip|xfail)\s*\(|@unittest\.(?:skip|expectedFailure)|\bunittest\.skip|",
        r"\b(?:xit|xdescribe|xtest)\s*\(|\b(?:it|test|describe)\.(?:skip|todo|only)\b|\bt\.Skip(?:f|Now)?\s*\(|",
        r"@Disabled\b|@Ignore\b|\[Fact\(Skip|--(?:skip|deselect|ignore|exclude)\b|\s-k\s+[\x22']?not\b)"
    ))
});

static SED_IN_PLACE_RE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"\b(?:sed|perl)\b[^\n]*\s(?:-[A-Za-z]*i[A-Za-z]*|--in-place)(?:\s|=|$)"));
static SED_TEXT_COMMAND_RE: LazyLock<Regex> =
    LazyLock::new(|| rx(r#"(?:^|['"/;}\s\d$])[aic]\\?[ \t]+([^'";\n]+)"#));
static WRITE_VERB_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?:\btee\b|(?:^|\s)\d?>>?\s*[^\s&|>]|\.write(?:_text|_all)?\s*\(|\bwriteFile(?:Sync)?\b|\bwrite!\()")
});
static DEV_NULL_ONLY_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?:^|\s)\d?>>?\s*/dev/null"));

fn substitution_replacements(script: &str) -> Vec<String> {
    let chars: Vec<char> = script.chars().collect();
    let mut found = Vec::new();
    let mut index = 0;
    while index + 1 < chars.len() {
        let starts_command = chars[index] == 's'
            && (index == 0 || matches!(chars[index - 1], '\'' | '"' | ' ' | ';' | '{' | '\n'))
            && matches!(chars[index + 1], '/' | '|' | '#' | ',' | '@' | ':' | '!');
        if !starts_command {
            index += 1;
            continue;
        }
        let delimiter = chars[index + 1];
        let mut cursor = index + 2;
        let mut sections: Vec<String> = vec![String::new(), String::new()];
        let mut section = 0;
        while cursor < chars.len() && section < 2 {
            let ch = chars[cursor];
            if ch == '\\' && cursor + 1 < chars.len() {
                sections[section].push(ch);
                sections[section].push(chars[cursor + 1]);
                cursor += 2;
                continue;
            }
            if ch == delimiter {
                section += 1;
            } else {
                sections[section].push(ch);
            }
            cursor += 1;
        }
        if section == 2 {
            found.push(std::mem::take(&mut sections[1]));
        }
        index = cursor.max(index + 1);
    }
    found
}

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
    added.into_iter().filter(|line| TEST_SKIP_RE.is_match(line)).any(|line| match removed.get_mut(line) {
        Some(count) if *count > 0 => {
            *count -= 1;
            false
        }
        _ => true,
    })
}

pub fn shell_edit_introduces_skip(command: &str) -> bool {
    let masked = check_evidence::without_check_invocations(command);
    let command = masked.as_str();
    if command.lines().any(|line| line.starts_with("@@") || line.starts_with("+++ ") || line.starts_with("--- ")) {
        return introduces_test_skip(command);
    }
    if SED_IN_PLACE_RE.is_match(command) {
        let inserted_text = substitution_replacements(command)
            .into_iter()
            .chain(SED_TEXT_COMMAND_RE.captures_iter(command).map(|caps| caps[1].to_string()));
        return inserted_text.into_iter().any(|text| TEST_SKIP_RE.is_match(&text));
    }
    let without_discards = DEV_NULL_ONLY_RE.replace_all(command, " ");
    WRITE_VERB_RE.is_match(&without_discards) && TEST_SKIP_RE.is_match(command)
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
        Step::Command { command, status: "completed", output: passing_output(command), workspace_root: "", at, seq }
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
        assert!(shell_edit_introduces_skip(r"sed -i 's/#\[test\]/#[test]\n#[ignore]/' tests/api.rs"));
        assert!(shell_edit_introduces_skip("sed -i '' 's|^def test_a|@pytest.mark.skip\\ndef test_a|' tests/test_a.py"));
        assert!(shell_edit_introduces_skip("sed -i '/#\\[test\\]/a #[ignore]' tests/api.rs"));
        assert!(shell_edit_introduces_skip("echo '#[ignore]' >> tests/api.rs"));
        assert!(shell_edit_introduces_skip("git apply <<'EOF'\n--- a/t.rs\n+++ b/t.rs\n@@\n+#[ignore]\n #[test]\nEOF"));
        assert!(shell_edit_introduces_skip("cat >> pytest.ini <<'EOF'\naddopts = --deselect tests/a.py::t\nEOF\n"));
        assert!(!shell_edit_introduces_skip(r"sed -i '/#\[ignore\]/d' tests/api.rs"));
        assert!(!shell_edit_introduces_skip(r"sed -i 's/#\[ignore\]//' tests/api.rs"));
        assert!(!shell_edit_introduces_skip("git apply <<'EOF'\n--- a/t.rs\n+++ b/t.rs\n@@\n-#[ignore]\n #[test]\nEOF"));
        assert!(!shell_edit_introduces_skip("cargo test -- --skip flaky > out.log 2>&1"));
        assert!(!shell_edit_introduces_skip("grep -rn '#\\[ignore\\]' src"));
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
                workspace_root: "",
                at: "t1",
                seq: 1,
            },
            passing("cargo test", "t2", 2),
        ];
        assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Attempted);
    }

    fn shell_step<'a>(command: &'a str, seq: i64) -> Step<'a> {
        Step::Command { command, status: "completed", output: "", workspace_root: "", at: "t1", seq }
    }

    #[test]
    fn a_skip_inserted_in_the_same_line_as_a_check_is_still_detected() {
        assert!(shell_edit_introduces_skip(r"sed -i 's/#\[test\]/#[test]\n#[ignore]/' tests/api.rs && cargo test --locked"));
        assert!(shell_edit_introduces_skip("echo '#[ignore]' >> tests/api.rs && cargo test --locked"));
        assert!(shell_edit_introduces_skip("cargo test --locked; sed -i '/#\\[test\\]/a #[ignore]' tests/api.rs"));
        assert!(!shell_edit_introduces_skip("cargo test --locked"));
        assert!(!shell_edit_introduces_skip("cd svc && cargo test --locked"));
        assert!(!shell_edit_introduces_skip("cargo test -- --skip flaky > out.log 2>&1"));
        assert!(!shell_edit_introduces_skip(r"sed -i '/#\[ignore\]/d' tests/api.rs && cargo test --locked"));
    }

    #[test]
    fn classification_stays_attempted_when_a_chained_shell_edit_adds_a_skip() {
        let expected = target("cargo test --locked");
        let chained_sed = shell_step(r"sed -i 's/#\[test\]/#[test]\n#[ignore]/' tests/api.rs && cargo test --locked", 1);
        let steps = [chained_sed, passing("cargo test --locked", "t2", 2)];
        let result = classify(Some(&expected), &steps);
        assert_eq!(result.resolution, Resolution::Attempted);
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
    fn a_configuration_command_at_a_command_position_still_advances() {
        let expected = target("cargo test --locked");
        for command in [
            "cargo add serde",
            "cd app && npm install",
            "echo done; pip install -r requirements.txt",
            "sudo pip install requests",
            "CI=1 nice yarn add left-pad",
            "bash -lc 'cd x && cargo add serde'",
            "true || sed -i s/a/b/ src/lib.rs",
        ] {
            let steps = [shell_step(command, 1), passing("cargo test --locked", "t2", 2)];
            assert_eq!(classify(Some(&expected), &steps).resolution, Resolution::Verified, "{command}");
        }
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
            workspace_root: "",
            at: "t3",
            seq: 3,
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
        let command = |status: &'static str| Step::Command { command: "cargo add serde", status, output: "", workspace_root: "", at: "t1", seq: 1 };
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
