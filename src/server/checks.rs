use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    Passed,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckTool {
    CargoTest,
    CargoBuild,
    Pytest,
    GoTest,
    GoBuild,
    JavaScriptScript,
    Make,
    Mypy,
    Ruff,
    Tsc,
    Eslint,
    SwiftTest,
    SwiftBuild,
    Gradle,
    Maven,
}

const MAX_WRAPPER_DEPTH: usize = 3;

fn rx(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("invalid check pattern: {err}"))
}

static FAILURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?m)(test result: FAILED|\.\.\. FAILED|^FAILED\b|^FAIL\b|^--- FAIL|",
        r"(?i:\b[1-9][0-9]* (?:failed|failing|errors?)\b)|error\[E[0-9]+\]|error TS[0-9]+|",
        r"Traceback \(most recent call last\)|^\s*error(?:\[[^\]]*\])?:|: error:|",
        r"Found [1-9][0-9]* errors?|✖ [0-9]+ problems?|npm ERR!|BUILD FAILED|BUILD FAILURE|^\[ERROR\]|could not compile)"
    ))
});

static TRUNCATED_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"\.\.\. \[\+[0-9]+ chars\]\s*$"));

static EXIT_ZERO_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\bexit(?:ed)?(?:\s+with)?(?:\s+(?:code|status))?\s*[:=]?\s*0\b"));

static CARGO_TEST_SUCCESS_RE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"test result: ok\.|Summary \[[^\]]*\]\s+[0-9]+ tests? run: [0-9]+ passed"));
static CARGO_BUILD_SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?m)^\s*Finished\b"));
static PYTEST_SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"\b[0-9]+ passed\b"));
static GO_TEST_SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?m)^ok\s"));
static JAVASCRIPT_SUCCESS_RE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"\b[0-9]+ passed\b|\b[0-9]+ passing\b|compiled successfully|built in |Done in "));
static MYPY_SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"Success: no issues found"));
static RUFF_SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"All checks passed"));
static SWIFT_TEST_SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"Executed [0-9]+ tests?, with 0 failures"));
static SWIFT_BUILD_SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"Build complete"));
static GRADLE_SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"BUILD SUCCESSFUL"));
static MAVEN_SUCCESS_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"BUILD SUCCESS\b"));

fn success_pattern(tool: CheckTool) -> Option<&'static Regex> {
    match tool {
        CheckTool::CargoTest => Some(&CARGO_TEST_SUCCESS_RE),
        CheckTool::CargoBuild => Some(&CARGO_BUILD_SUCCESS_RE),
        CheckTool::Pytest => Some(&PYTEST_SUCCESS_RE),
        CheckTool::GoTest => Some(&GO_TEST_SUCCESS_RE),
        CheckTool::JavaScriptScript => Some(&JAVASCRIPT_SUCCESS_RE),
        CheckTool::Mypy => Some(&MYPY_SUCCESS_RE),
        CheckTool::Ruff => Some(&RUFF_SUCCESS_RE),
        CheckTool::SwiftTest => Some(&SWIFT_TEST_SUCCESS_RE),
        CheckTool::SwiftBuild => Some(&SWIFT_BUILD_SUCCESS_RE),
        CheckTool::Gradle => Some(&GRADLE_SUCCESS_RE),
        CheckTool::Maven => Some(&MAVEN_SUCCESS_RE),
        CheckTool::GoBuild | CheckTool::Make | CheckTool::Tsc | CheckTool::Eslint => None,
    }
}

fn basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else { return false };
    !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn shell_quote(word: &str) -> String {
    let plain = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "_./:=@%+,-".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn command_value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(words) => Some(words.iter().filter_map(Value::as_str).map(shell_quote).collect::<Vec<_>>().join(" ")),
        _ => None,
    }
}

pub fn command_line(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
            let direct = command_value_text(&parsed);
            let named = ["command", "cmd"].iter().find_map(|key| parsed.get(*key).and_then(command_value_text));
            if let Some(text) = named.or(direct) {
                return text;
            }
        }
    }
    trimmed.to_string()
}

struct SegmentSplitter {
    segments: Vec<Vec<String>>,
    tokens: Vec<String>,
    current: String,
    in_token: bool,
}

impl SegmentSplitter {
    fn end_token(&mut self) {
        if self.in_token {
            self.tokens.push(std::mem::take(&mut self.current));
            self.in_token = false;
        }
    }

    fn end_segment(&mut self) {
        self.end_token();
        if !self.tokens.is_empty() {
            self.segments.push(std::mem::take(&mut self.tokens));
        }
    }

    fn push_char(&mut self, c: char) {
        self.current.push(c);
        self.in_token = true;
    }
}

fn split_segments(command: &str) -> Vec<Vec<String>> {
    let chars: Vec<char> = command.chars().collect();
    let mut splitter = SegmentSplitter { segments: Vec::new(), tokens: Vec::new(), current: String::new(), in_token: false };
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        let next = chars.get(index + 1).copied();
        match quote {
            Some(open) if c == open => quote = None,
            Some('"') if c == '\\' && next.is_some() => {
                splitter.push_char(next.unwrap_or(c));
                index += 1;
            }
            Some(_) => splitter.push_char(c),
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    splitter.in_token = true;
                }
                '\\' if next.is_some() => {
                    splitter.push_char(next.unwrap_or(c));
                    index += 1;
                }
                '\n' | ';' | '(' | ')' => splitter.end_segment(),
                '|' => {
                    if next == Some('|') {
                        index += 1;
                    }
                    splitter.end_segment();
                }
                '&' => {
                    let is_redirect = (index > 0 && chars[index - 1] == '>') || next == Some('>');
                    if is_redirect {
                        splitter.push_char(c);
                    } else {
                        if next == Some('&') {
                            index += 1;
                        }
                        splitter.end_segment();
                    }
                }
                c if c.is_whitespace() => splitter.end_token(),
                c => splitter.push_char(c),
            },
        }
        index += 1;
    }
    splitter.end_segment();
    splitter.segments
}

fn positionals(args: &[String]) -> impl Iterator<Item = &str> {
    args.iter().map(String::as_str).filter(|arg| !arg.starts_with('-') && !arg.starts_with('+'))
}

fn javascript_script_is_check(script: &str) -> bool {
    ["test", "build", "lint", "typecheck", "type-check", "check"].iter().any(|prefix| script.starts_with(prefix))
}

fn tool_for_program(program: &str, args: &[String]) -> Option<CheckTool> {
    let mut words = positionals(args);
    match program {
        "cargo" => match words.next()? {
            "test" | "nextest" => Some(CheckTool::CargoTest),
            "build" | "check" | "clippy" => Some(CheckTool::CargoBuild),
            _ => None,
        },
        "npm" | "pnpm" | "yarn" | "bun" => {
            let first = words.next()?;
            match first {
                "run" | "run-script" => words.next().filter(|script| javascript_script_is_check(script)).map(|_| CheckTool::JavaScriptScript),
                "exec" | "x" | "dlx" => {
                    let rest: Vec<String> = positionals(args).skip(1).map(str::to_string).collect();
                    let runner = rest.first()?;
                    tool_for_program(basename(runner), &rest[1..])
                }
                script if javascript_script_is_check(script) => Some(CheckTool::JavaScriptScript),
                _ => None,
            }
        }
        "pytest" | "py.test" => Some(CheckTool::Pytest),
        "mypy" => Some(CheckTool::Mypy),
        "tsc" => Some(CheckTool::Tsc),
        "eslint" => Some(CheckTool::Eslint),
        "ruff" => match words.next() {
            None | Some("check") => Some(CheckTool::Ruff),
            _ => None,
        },
        "go" => match words.next()? {
            "test" => Some(CheckTool::GoTest),
            "build" | "vet" => Some(CheckTool::GoBuild),
            _ => None,
        },
        "make" | "gmake" => words.any(|target| matches!(target, "test" | "check" | "build" | "lint")).then_some(CheckTool::Make),
        "swift" => match words.next()? {
            "test" => Some(CheckTool::SwiftTest),
            "build" => Some(CheckTool::SwiftBuild),
            _ => None,
        },
        "gradle" | "gradlew" => words.any(|task| matches!(task, "test" | "build" | "check")).then_some(CheckTool::Gradle),
        "mvn" | "mvnw" => words.any(|goal| matches!(goal, "test" | "verify")).then_some(CheckTool::Maven),
        python if python.starts_with("python") => {
            let module_index = args.iter().position(|arg| arg == "-m")? + 1;
            match args.get(module_index)?.as_str() {
                "pytest" => Some(CheckTool::Pytest),
                "mypy" => Some(CheckTool::Mypy),
                "ruff" => Some(CheckTool::Ruff),
                _ => None,
            }
        }
        _ => None,
    }
}

fn skip_leading_flags(tokens: &[String], mut index: usize) -> usize {
    while tokens.get(index).is_some_and(|token| token.starts_with('-')) {
        index += 1;
    }
    index
}

fn segment_tool(tokens: &[String], depth: usize) -> Option<CheckTool> {
    let mut index = 0;
    loop {
        let token = tokens.get(index)?;
        if is_env_assignment(token) {
            index += 1;
            continue;
        }
        match basename(token) {
            "env" | "time" | "command" | "exec" | "nohup" | "sudo" | "npx" | "bunx" => {
                index = skip_leading_flags(tokens, index + 1);
            }
            "nice" => {
                index += 1;
                match tokens.get(index).map(String::as_str) {
                    Some("-n") => index += 2,
                    Some(flag) if flag.len() > 1 && flag.starts_with('-') && flag[1..].chars().all(|c| c.is_ascii_digit()) => index += 1,
                    _ => {}
                }
            }
            "ionice" => {
                index += 1;
                while let Some(flag) = tokens.get(index).filter(|flag| flag.starts_with('-')) {
                    index += if matches!(flag.as_str(), "-c" | "-n" | "-p" | "-P" | "-u") { 2 } else { 1 };
                }
            }
            "uv" | "poetry" | "pdm" | "hatch" | "pipenv" => {
                if tokens.get(index + 1).map(String::as_str) != Some("run") {
                    return None;
                }
                index = skip_leading_flags(tokens, index + 2);
            }
            "bash" | "sh" | "zsh" => {
                let flag = tokens.get(index + 1)?;
                if !flag.starts_with('-') || !flag.contains('c') {
                    return None;
                }
                return script_tool(tokens.get(index + 2)?, depth + 1);
            }
            program => return tool_for_program(program, &tokens[index + 1..]),
        }
    }
}

fn script_tool(script: &str, depth: usize) -> Option<CheckTool> {
    if depth > MAX_WRAPPER_DEPTH {
        return None;
    }
    split_segments(script).iter().find_map(|segment| segment_tool(segment, depth))
}

pub fn check_tool(input: &str) -> Option<CheckTool> {
    script_tool(&command_line(input), 0)
}

pub fn assess(input: &str, status: &str, output: &str) -> Option<CheckOutcome> {
    let tool = check_tool(input)?;
    match status {
        "failed" => return Some(CheckOutcome::Failed),
        "completed" => {}
        _ => return None,
    }
    if FAILURE_RE.is_match(output) {
        return Some(CheckOutcome::Failed);
    }
    if TRUNCATED_RE.is_match(output) {
        return Some(CheckOutcome::Unknown);
    }
    let succeeded = success_pattern(tool).is_some_and(|pattern| pattern.is_match(output)) || EXIT_ZERO_RE.is_match(output);
    Some(if succeeded { CheckOutcome::Passed } else { CheckOutcome::Unknown })
}
