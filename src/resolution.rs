use regex::Regex;
use serde_json::{json, Value};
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
    pub same_check_passed: bool,
    pub error_recurred: bool,
    pub changed_files: usize,
}

impl Evidence {
    pub fn to_json(&self) -> Value {
        json!({
            "check_command": self.check_command,
            "same_check_passed": self.same_check_passed,
            "error_recurred": self.error_recurred,
            "changed_files": self.changed_files,
        })
    }

    pub fn from_json(value: &Value) -> Self {
        Self {
            check_command: value.get("check_command").and_then(Value::as_str).map(str::to_string),
            same_check_passed: value.get("same_check_passed").and_then(Value::as_bool).unwrap_or(false),
            error_recurred: value.get("error_recurred").and_then(Value::as_bool).unwrap_or(false),
            changed_files: value.get("changed_files").and_then(Value::as_u64).unwrap_or(0) as usize,
        }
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
    Command { command: &'a str, succeeded: bool, at: &'a str },
}

#[derive(Debug)]
pub struct Classification {
    pub resolution: Resolution,
    pub evidence: Evidence,
    pub verified_at: Option<String>,
}

pub fn classify(failed_command: Option<&str>, steps: &[Step]) -> Classification {
    let target = failed_command.map(normalize_check_command).filter(|command| !command.is_empty());
    let mut resolution = Resolution::Suggested;
    let mut changed: Vec<&str> = Vec::new();
    let mut skip_introduced = false;
    let mut same_check_passed = false;
    let mut verified_at = None;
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
            Step::Command { command, succeeded, at } => {
                let normalized = normalize_check_command(command);
                let is_target_check = target.as_deref() == Some(normalized.as_str());
                if is_target_check {
                    if *succeeded && !skip_introduced {
                        let next = resolution.advance(Event::CleanCheckPassed);
                        if next == Resolution::Verified {
                            resolution = next;
                            same_check_passed = true;
                            verified_at = Some((*at).to_string());
                            break;
                        }
                    }
                } else if CONFIG_COMMAND_RE.is_match(command) {
                    resolution = resolution.advance(Event::EditApplied);
                }
            }
        }
    }
    Classification {
        resolution,
        evidence: Evidence { check_command: target, same_check_passed, error_recurred: false, changed_files: changed.len() },
        verified_at,
    }
}

static CONFIG_COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)(?:^|[\s;&|])(?:sed\s+-i|git\s+(?:apply|restore|revert)|patch\s+-|cargo\s+(?:add|remove|update)\s|",
        r"(?:npm|pnpm|yarn|bun)\s+(?:install|add|remove|i)\b|pip3?\s+install|uv\s+(?:add|remove|pip\s+install)|",
        r"brew\s+install|rustup\s+(?:update|toolchain|default|override)|chmod\s|launchctl\s|",
        r"systemctl\s+(?:restart|reload|enable))"
    ))
});

static TEST_SKIP_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)(?:#\[\s*ignore\b|#\[\s*cfg\s*\(\s*skip|@pytest\.mark\.(?:skip|xfail)|\bpytest\.(?:skip|xfail)\s*\(|",
        r"@unittest\.(?:skip|expectedFailure)|\bunittest\.skip|\.skip\s*\(|\b(?:xit|xdescribe|xtest)\s*\(|",
        r"\b(?:it|test|describe)\.(?:skip|todo)\b|\bt\.Skip(?:f|Now)?\s*\(|@Disabled\b|@Ignore\b|\[Fact\(Skip|",
        r"--(?:skip|deselect|ignore|exclude)\b|\s-k\s+[\x22']?not\b)"
    ))
});

pub fn introduces_test_skip(diff: &str) -> bool {
    let added: Vec<&str> = diff.lines().filter(|line| line.starts_with('+') && !line.starts_with("+++")).collect();
    if added.is_empty() {
        return TEST_SKIP_RE.is_match(diff);
    }
    added.iter().any(|line| TEST_SKIP_RE.is_match(line))
}

static COMMAND_FIELD_RE: LazyLock<Regex> =
    LazyLock::new(|| rx(r#""(?:command|cmd)"\s*:\s*"((?:[^"\\]|\\.)*)""#));

fn unescape_json_fragment(raw: &str) -> String {
    serde_json::from_str::<String>(&format!("\"{raw}\"")).unwrap_or_else(|_| raw.to_string())
}

pub fn extract_command(chunk_text: &str) -> Option<String> {
    let start = chunk_text.find("\nInput: ")? + "\nInput: ".len();
    let rest = &chunk_text[start..];
    let input = rest[..rest.find("\nOutput: ").unwrap_or(rest.len())].trim();
    if input.is_empty() {
        return None;
    }
    if input.starts_with('{') {
        if let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(input) {
            for key in ["command", "cmd"] {
                match fields.get(key) {
                    Some(Value::String(command)) => return Some(command.clone()),
                    Some(Value::Array(parts)) => {
                        return Some(parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
                    }
                    _ => {}
                }
            }
            return None;
        }
        return COMMAND_FIELD_RE.captures(input).map(|caps| unescape_json_fragment(&caps[1]));
    }
    Some(input.to_string())
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Sequence,
    Pipe,
}

fn flush_word(word: &mut String, started: &mut bool, tokens: &mut Vec<Token>) {
    if *started {
        tokens.push(Token::Word(std::mem::take(word)));
        *started = false;
    }
}

fn tokenize(input: &str) -> Vec<Token> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        index += 1;
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            } else if ch == '\\' && open == '"' && index < chars.len() {
                word.push(chars[index]);
                index += 1;
            } else {
                word.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            '\\' if index < chars.len() => {
                let escaped = chars[index];
                index += 1;
                if escaped == '\n' {
                    flush_word(&mut word, &mut started, &mut tokens);
                } else {
                    word.push(escaped);
                    started = true;
                }
            }
            ' ' | '\t' | '\r' => flush_word(&mut word, &mut started, &mut tokens),
            '\n' | ';' => {
                flush_word(&mut word, &mut started, &mut tokens);
                tokens.push(Token::Sequence);
            }
            '&' if word.ends_with('>') || (!started && chars.get(index) == Some(&'>')) => {
                word.push('&');
                started = true;
            }
            '&' => {
                flush_word(&mut word, &mut started, &mut tokens);
                if chars.get(index) == Some(&'&') {
                    index += 1;
                }
                tokens.push(Token::Sequence);
            }
            '|' => {
                flush_word(&mut word, &mut started, &mut tokens);
                if chars.get(index) == Some(&'|') {
                    index += 1;
                    tokens.push(Token::Sequence);
                } else {
                    tokens.push(Token::Pipe);
                }
            }
            other => {
                word.push(other);
                started = true;
            }
        }
    }
    flush_word(&mut word, &mut started, &mut tokens);
    tokens
}

static REDIRECT_OPERATOR_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:\d*|&)(?:>>?|<)$"));
static REDIRECT_WORD_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:\d*|&)(?:>>?|<).+$"));
static ENV_ASSIGNMENT_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^[A-Za-z_][A-Za-z0-9_]*="));
static DURATION_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^\d+(?:\.\d+)?[smhd]?$"));

const NON_CHECK_COMMANDS: [&str; 9] = ["cd", "export", "source", ".", "set", "unset", "pushd", "popd", "true"];
const OUTPUT_FILTER_COMMANDS: [&str; 14] =
    ["tail", "head", "tee", "cat", "wc", "grep", "rg", "less", "more", "sort", "uniq", "cut", "tr", "column"];
const SHELL_NAMES: [&str; 3] = ["bash", "sh", "zsh"];

fn basename(word: &str) -> &str {
    let trimmed = word.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

fn is_path_like(word: &str) -> bool {
    word.contains('/') && !word.contains("://") && !word.contains(char::is_whitespace)
}

fn normalize_argument(word: &str) -> String {
    if word.starts_with('-') {
        return match word.split_once('=') {
            Some((flag, value)) if is_path_like(value) => format!("{flag}={}", basename(value)),
            _ => word.to_string(),
        };
    }
    if is_path_like(word) {
        basename(word).to_string()
    } else {
        word.to_string()
    }
}

fn strip_redirections(words: Vec<String>) -> Vec<String> {
    let mut kept = Vec::new();
    let mut iter = words.into_iter();
    while let Some(word) = iter.next() {
        if REDIRECT_OPERATOR_RE.is_match(&word) {
            iter.next();
        } else if !REDIRECT_WORD_RE.is_match(&word) {
            kept.push(word);
        }
    }
    kept
}

fn strip_wrappers(mut words: Vec<String>) -> Vec<String> {
    loop {
        let Some(first) = words.first() else { return words };
        if ENV_ASSIGNMENT_RE.is_match(first) {
            words.remove(0);
            continue;
        }
        let name = basename(first).to_string();
        let flag_at = |words: &[String], at: usize| words.get(at).is_some_and(|w| w.starts_with('-') && w.len() > 1);
        match name.as_str() {
            "env" => {
                words.remove(0);
                while flag_at(&words, 0) {
                    words.remove(0);
                }
            }
            "nice" => {
                words.remove(0);
                if words.first().is_some_and(|w| w == "-n") {
                    words.drain(..words.len().min(2));
                } else if flag_at(&words, 0) {
                    words.remove(0);
                }
            }
            "ionice" => {
                words.remove(0);
                while flag_at(&words, 0) {
                    let takes_value = matches!(words[0].as_str(), "-c" | "-n" | "-p" | "-P" | "-u");
                    words.drain(..words.len().min(if takes_value { 2 } else { 1 }));
                }
            }
            "time" | "command" | "exec" | "sudo" | "nohup" => {
                words.remove(0);
            }
            "timeout" => {
                words.remove(0);
                while flag_at(&words, 0) {
                    words.remove(0);
                }
                if words.first().is_some_and(|w| DURATION_RE.is_match(w)) {
                    words.remove(0);
                }
            }
            _ => return words,
        }
    }
}

fn unwrap_shell_command(words: &[String]) -> Option<String> {
    let name = basename(words.first()?);
    if !SHELL_NAMES.contains(&name) {
        return None;
    }
    let flag_index = words.iter().skip(1).position(|w| w.starts_with('-') && w.len() > 1 && w[1..].contains('c'))? + 1;
    words.get(flag_index + 1).cloned()
}

fn normalize_stage(words: Vec<String>) -> Option<String> {
    let words = strip_wrappers(strip_redirections(words));
    if words.is_empty() {
        return None;
    }
    if let Some(inner) = unwrap_shell_command(&words) {
        let normalized = normalize_check_command(&inner);
        return Some(normalized).filter(|text| !text.is_empty());
    }
    let mut parts = vec![basename(&words[0]).to_string()];
    parts.extend(words[1..].iter().map(|word| normalize_argument(word)));
    Some(parts.join(" "))
}

fn normalize_segment(tokens: Vec<Token>) -> Option<String> {
    let mut stages: Vec<Vec<String>> = vec![Vec::new()];
    for token in tokens {
        match token {
            Token::Word(word) => stages.last_mut().expect("stage").push(word),
            Token::Pipe => stages.push(Vec::new()),
            Token::Sequence => {}
        }
    }
    let first_word = stages[0].first().map(|w| basename(w).to_string())?;
    if NON_CHECK_COMMANDS.contains(&first_word.as_str()) {
        return None;
    }
    let keep_all_stages = stages.iter().skip(1).any(|stage| {
        let words = strip_wrappers(strip_redirections(stage.clone()));
        words.first().is_none_or(|w| !OUTPUT_FILTER_COMMANDS.contains(&basename(w)))
    });
    let stage_limit = if keep_all_stages { stages.len() } else { 1 };
    let rendered: Vec<String> = stages.into_iter().take(stage_limit).filter_map(normalize_stage).collect();
    if rendered.is_empty() {
        None
    } else {
        Some(rendered.join(" | "))
    }
}

pub fn normalize_check_command(raw: &str) -> String {
    let mut segments: Vec<Vec<Token>> = vec![Vec::new()];
    for token in tokenize(raw) {
        if token == Token::Sequence {
            segments.push(Vec::new());
        } else {
            segments.last_mut().expect("segment").push(token);
        }
    }
    segments.into_iter().filter_map(normalize_segment).collect::<Vec<_>>().join(" && ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_strips_env_wrappers_directories_and_output_filters() {
        let variants = [
            "cargo test --locked",
            "CARGO_TARGET_DIR=/tmp/target-x CARGO_BUILD_JOBS=4 nice -n 10 cargo test --locked",
            "cd /Volumes/work/repo && cargo test --locked 2>&1 | tail -40",
            "/usr/local/bin/cargo test --locked > /tmp/out.log 2>&1",
            "bash -lc 'cd ~/repo && env RUST_LOG=debug cargo test --locked'",
            "time timeout 600 cargo test --locked",
        ];
        for variant in variants {
            assert_eq!(normalize_check_command(variant), "cargo test --locked", "variant: {variant}");
        }
    }

    #[test]
    fn normalization_keeps_arguments_that_change_the_check() {
        assert_ne!(normalize_check_command("cargo test"), normalize_check_command("cargo test -- --skip flaky"));
        assert_ne!(normalize_check_command("pytest tests/a.py"), normalize_check_command("pytest tests/b.py"));
        assert_eq!(
            normalize_check_command("pytest /home/user/repo/tests/a.py -q"),
            normalize_check_command("pytest tests/a.py -q")
        );
        assert_eq!(
            normalize_check_command("cargo test --manifest-path=/a/b/Cargo.toml"),
            "cargo test --manifest-path=Cargo.toml"
        );
    }

    #[test]
    fn normalization_keeps_pipelines_that_transform_data() {
        assert_eq!(normalize_check_command("cat input.txt | python check.py"), "cat input.txt | python check.py");
    }

    #[test]
    fn command_is_read_from_plain_and_json_chunk_input() {
        let plain = "[command_execution] (failed)\nInput: cargo test --locked\nOutput: boom";
        assert_eq!(extract_command(plain).as_deref(), Some("cargo test --locked"));
        let json_input = "[command_execution] (failed)\nInput: {\"command\":\"cargo test\",\"description\":\"run\"}\nOutput: boom";
        assert_eq!(extract_command(json_input).as_deref(), Some("cargo test"));
        let truncated = "[command_execution] (failed)\nInput: {\"command\":\"cargo test \\\"x\\\"\",\"description\":\"run th";
        assert_eq!(extract_command(truncated).as_deref(), Some("cargo test \"x\""));
        assert_eq!(extract_command("[error]\nOutput: boom"), None);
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

    fn edit<'a>(paths: &'a [String], diff: &'a str) -> Step<'a> {
        Step::Edit { paths, diff }
    }

    #[test]
    fn classification_requires_edit_then_same_clean_check() {
        let paths = vec!["src/lib.rs".to_string()];
        let steps = [
            Step::Command { command: "cargo test", succeeded: true, at: "t1" },
            edit(&paths, "+fix"),
            Step::Command { command: "cd /repo && cargo test 2>&1 | tail -5", succeeded: true, at: "t3" },
        ];
        let result = classify(Some("cargo test"), &steps);
        assert_eq!(result.resolution, Resolution::Verified);
        assert_eq!(result.verified_at.as_deref(), Some("t3"));
        assert!(result.evidence.same_check_passed);
        assert_eq!(result.evidence.changed_files, 1);
        assert_eq!(result.evidence.confidence(result.resolution), Confidence::High);
    }

    #[test]
    fn classification_stays_attempted_when_pass_follows_added_skip() {
        let paths = vec!["src/lib.rs".to_string()];
        let steps = [edit(&paths, "+#[ignore]"), Step::Command { command: "cargo test", succeeded: true, at: "t2" }];
        let result = classify(Some("cargo test"), &steps);
        assert_eq!(result.resolution, Resolution::Attempted);
        assert!(!result.evidence.same_check_passed);
        assert_eq!(result.verified_at, None);
    }

    #[test]
    fn classification_stays_suggested_without_edit_or_command() {
        let steps = [Step::Command { command: "cargo test", succeeded: true, at: "t2" }];
        assert_eq!(classify(Some("cargo test"), &steps).resolution, Resolution::Suggested);
        let paths = vec!["a.rs".to_string()];
        let edit_only = [edit(&paths, "+x")];
        assert_eq!(classify(None, &edit_only).resolution, Resolution::Attempted);
        let different_check = [edit(&paths, "+x"), Step::Command { command: "cargo build", succeeded: true, at: "t3" }];
        assert_eq!(classify(Some("cargo test"), &different_check).resolution, Resolution::Attempted);
    }
}
