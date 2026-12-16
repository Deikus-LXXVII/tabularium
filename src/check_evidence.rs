use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

fn rx(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("invalid check evidence pattern: {err}"))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CheckScope {
    pub working_dirs: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl CheckScope {
    pub fn describe(&self) -> String {
        let dirs = if self.working_dirs.is_empty() { ".".to_string() } else { self.working_dirs.join(",") };
        let env = self.env.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join(" ");
        if env.is_empty() {
            format!("dir={dirs}")
        } else {
            format!("dir={dirs} env={env}")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CheckIdentity {
    pub normalized: String,
    pub scope: CheckScope,
}

impl CheckIdentity {
    pub fn key(&self) -> String {
        check_key(&self.normalized, &self.scope.describe())
    }
}

pub fn check_key(normalized: &str, scope: &str) -> String {
    format!("{scope}|{normalized}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unproven {
    StatusNotCompleted(String),
    FailureSwallowed,
    TestsFiltered,
    TestSelectingEnvironment,
    OutputShowsFailure,
    OutputTruncated,
}

impl Unproven {
    pub fn describe(&self) -> String {
        match self {
            Unproven::StatusNotCompleted(status) => format!("status is '{status}', not 'completed'"),
            Unproven::FailureSwallowed => "the shell command line hides the check's exit status".to_string(),
            Unproven::TestsFiltered => "arguments skip, exclude or narrow the tests".to_string(),
            Unproven::TestSelectingEnvironment => "an environment variable selects or skips tests".to_string(),
            Unproven::OutputShowsFailure => "the output contains a failure marker".to_string(),
            Unproven::OutputTruncated => "the output is truncated without a success marker".to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckRun {
    NotACheck,
    Passed { normalized: String, scope: CheckScope },
    Failed,
    Unproven(Unproven),
}

impl CheckRun {
    pub fn identity(&self) -> Option<CheckIdentity> {
        match self {
            CheckRun::Passed { normalized, scope } => Some(CheckIdentity { normalized: normalized.clone(), scope: scope.clone() }),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CommandRun<'a> {
    pub command: &'a str,
    pub status: &'a str,
    pub output: &'a str,
    pub workspace_root: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandChunk {
    pub command: String,
    pub output: String,
}

pub fn evaluate(run: &CommandRun) -> CheckRun {
    let analysis = analyze_command(run.command, run.workspace_root);
    if analysis.checks.is_empty() {
        return CheckRun::NotACheck;
    }
    match run.status {
        "completed" => {}
        "failed" => return CheckRun::Failed,
        other => return CheckRun::Unproven(Unproven::StatusNotCompleted(other.to_string())),
    }
    if analysis.checks.iter().any(|check| check.swallowed) {
        return CheckRun::Unproven(Unproven::FailureSwallowed);
    }
    if analysis.checks.iter().any(|check| check.filtered) {
        return CheckRun::Unproven(Unproven::TestsFiltered);
    }
    if analysis.checks.iter().any(|check| check.selecting_environment) {
        return CheckRun::Unproven(Unproven::TestSelectingEnvironment);
    }
    if FAILURE_MARKER_RE.is_match(run.output) {
        return CheckRun::Unproven(Unproven::OutputShowsFailure);
    }
    if TRUNCATION_RE.is_match(run.output) && !SUCCESS_MARKER_RE.is_match(run.output) {
        return CheckRun::Unproven(Unproven::OutputTruncated);
    }
    let identity = analysis.identity();
    CheckRun::Passed { normalized: identity.normalized, scope: identity.scope }
}

pub fn identify(command: &str, workspace_root: &str) -> Option<CheckIdentity> {
    let analysis = analyze_command(command, workspace_root);
    if analysis.checks.is_empty() {
        None
    } else {
        Some(analysis.identity())
    }
}

pub fn parse_command_chunk(chunk_text: &str) -> Option<CommandChunk> {
    let start = chunk_text.find("\nInput: ")? + "\nInput: ".len();
    let rest = &chunk_text[start..];
    let input_end = rest.find("\nOutput: ");
    let input = rest[..input_end.unwrap_or(rest.len())].trim();
    if input.is_empty() {
        return None;
    }
    let output = input_end.map(|at| rest[at + "\nOutput: ".len()..].to_string()).unwrap_or_default();
    let command = command_from_input(input)?;
    Some(CommandChunk { command, output })
}

pub fn extract_command(chunk_text: &str) -> Option<String> {
    parse_command_chunk(chunk_text).map(|chunk| chunk.command)
}

static COMMAND_FIELD_RE: LazyLock<Regex> = LazyLock::new(|| rx(r#""(?:command|cmd)"\s*:\s*"((?:[^"\\]|\\.)*)""#));

fn unescape_json_fragment(raw: &str) -> String {
    serde_json::from_str::<String>(&format!("\"{raw}\"")).unwrap_or_else(|_| raw.to_string())
}

fn command_from_input(input: &str) -> Option<String> {
    if !input.starts_with('{') {
        return Some(input.to_string());
    }
    if let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(input) {
        for key in ["command", "cmd"] {
            match fields.get(key) {
                Some(Value::String(command)) => return Some(command.clone()),
                Some(Value::Array(parts)) => return Some(parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")),
                _ => {}
            }
        }
        return None;
    }
    COMMAND_FIELD_RE.captures(input).map(|caps| unescape_json_fragment(&caps[1]))
}

static FAILURE_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?m)(?:\bFAILED\b|\berror\[E?\w+\]|\berror TS\d+|--- FAIL|^FAIL\b|\tFAIL\b|FAIL\t|\b[1-9]\d* (?:failed|failing|errors?)\b|",
        r"\bpanicked at\b|\berror: could not compile|\bnpm ERR!|Traceback \(most recent call last\)|\bAssertionError\b|",
        r"^failures:\s*$|\b[Ee]xit code [1-9]\d*\b|\berror: test failed|\bcommand not found\b)"
    ))
});

static TRUNCATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)(?:\btruncated\b|\[\s*\.\.\.\s*\]|\blines? (?:omitted|elided|hidden)\b|\boutput (?:was )?cut\b|(?:\.\.\.|…)\s*$)")
});

static SUCCESS_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?m)(?:test result: ok|\b[1-9]\d* passed\b|^ok\s|^PASS\b|All checks passed|Success: no issues found|",
        r"no issues found|\bFinished\b|\b0 errors\b|✓)"
    ))
});

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Connector {
    And,
    Or,
    Semicolon,
    Background,
    End,
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Pipe,
    Connector(Connector),
}

fn flush_word(word: &mut String, started: &mut bool, tokens: &mut Vec<Token>) {
    if *started {
        tokens.push(Token::Word(std::mem::take(word)));
        *started = false;
    }
}

fn strip_heredoc_bodies(input: &str) -> String {
    static HEREDOC_RE: LazyLock<Regex> = LazyLock::new(|| rx(r#"<<-?\s*['"]?([A-Za-z_][A-Za-z0-9_]*)['"]?"#));
    let mut kept: Vec<&str> = Vec::new();
    let mut terminator: Option<String> = None;
    for line in input.lines() {
        if let Some(end) = &terminator {
            if line.trim() == end {
                terminator = None;
            }
            continue;
        }
        if let Some(caps) = HEREDOC_RE.captures(line) {
            terminator = Some(caps[1].to_string());
        }
        kept.push(line);
    }
    kept.join("\n")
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
                tokens.push(Token::Connector(Connector::Semicolon));
            }
            '&' if word.ends_with('>') || (!started && chars.get(index) == Some(&'>')) => {
                word.push('&');
                started = true;
            }
            '&' => {
                flush_word(&mut word, &mut started, &mut tokens);
                if chars.get(index) == Some(&'&') {
                    index += 1;
                    tokens.push(Token::Connector(Connector::And));
                } else {
                    tokens.push(Token::Connector(Connector::Background));
                }
            }
            '|' => {
                flush_word(&mut word, &mut started, &mut tokens);
                match chars.get(index) {
                    Some('|') => {
                        index += 1;
                        tokens.push(Token::Connector(Connector::Or));
                    }
                    Some('&') => {
                        index += 1;
                        tokens.push(Token::Pipe);
                    }
                    _ => tokens.push(Token::Pipe),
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

struct Pipeline {
    stages: Vec<Vec<String>>,
    connector: Connector,
}

fn parse_pipelines(input: &str) -> Vec<Pipeline> {
    let mut pipelines: Vec<Pipeline> = Vec::new();
    let mut stages: Vec<Vec<String>> = vec![Vec::new()];
    for token in tokenize(&strip_heredoc_bodies(input)) {
        match token {
            Token::Word(word) => stages.last_mut().expect("stage").push(word),
            Token::Pipe => stages.push(Vec::new()),
            Token::Connector(connector) => {
                let finished = std::mem::replace(&mut stages, vec![Vec::new()]);
                if finished.iter().any(|stage| !stage.is_empty()) {
                    pipelines.push(Pipeline { stages: finished, connector });
                } else if let Some(previous) = pipelines.last_mut() {
                    if matches!(connector, Connector::Background) {
                        previous.connector = Connector::Background;
                    }
                }
            }
        }
    }
    if stages.iter().any(|stage| !stage.is_empty()) {
        pipelines.push(Pipeline { stages, connector: Connector::End });
    }
    if let Some(last) = pipelines.last_mut() {
        if last.connector == Connector::Semicolon {
            last.connector = Connector::End;
        }
    }
    pipelines
}

static REDIRECT_OPERATOR_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:\d*|&)(?:>>?|<)$"));
static REDIRECT_WORD_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:\d*|&)(?:>>?|<).+$"));
static ENV_ASSIGNMENT_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$"));
static DURATION_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^\d+(?:\.\d+)?[smhd]?$"));
static SELECTING_ENV_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)^(?:PYTEST_ADDOPTS|PYTEST_PLUGINS|GOFLAGS|TEST_ARGS|TESTARGS|TEST_FILTER|TESTFILTER|TEST_PATTERN|JEST_ARGS|NEXTEST_.*|CARGO_TEST.*|.*(?:^|_)(?:SKIP|DESELECT|EXCLUDE|IGNORE|IGNORED)(?:_|$).*)$")
});

const HARMLESS_ENV: [&str; 22] = [
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_JOBS",
    "CARGO_HOME",
    "CARGO_TERM_COLOR",
    "CARGO_INCREMENTAL",
    "RUST_LOG",
    "RUST_BACKTRACE",
    "RUST_LIB_BACKTRACE",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "TERM",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LC_ALL",
    "PYTHONUNBUFFERED",
    "PYTHONDONTWRITEBYTECODE",
    "UV_CACHE_DIR",
    "PIP_DISABLE_PIP_VERSION_CHECK",
];

const SHELL_NAMES: [&str; 4] = ["bash", "sh", "zsh", "dash"];

fn basename(word: &str) -> &str {
    let trimmed = word.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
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

fn is_flag(words: &[String], at: usize) -> bool {
    words.get(at).is_some_and(|word| word.starts_with('-') && word.len() > 1)
}

fn strip_wrappers(mut words: Vec<String>) -> (Vec<String>, Vec<(String, String)>) {
    let mut assigned: Vec<(String, String)> = Vec::new();
    loop {
        let Some(first) = words.first() else { return (words, assigned) };
        if let Some(caps) = ENV_ASSIGNMENT_RE.captures(first) {
            assigned.push((caps[1].to_string(), caps[2].to_string()));
            words.remove(0);
            continue;
        }
        let name = basename(first).to_string();
        match name.as_str() {
            "env" => {
                words.remove(0);
                while is_flag(&words, 0) {
                    let takes_value = matches!(words[0].as_str(), "-u" | "-C" | "-S");
                    words.drain(..words.len().min(if takes_value { 2 } else { 1 }));
                }
            }
            "nice" => {
                words.remove(0);
                if words.first().is_some_and(|word| word == "-n") {
                    words.drain(..words.len().min(2));
                } else if is_flag(&words, 0) {
                    words.remove(0);
                }
            }
            "ionice" => {
                words.remove(0);
                while is_flag(&words, 0) {
                    let takes_value = matches!(words[0].as_str(), "-c" | "-n" | "-p" | "-P" | "-u");
                    words.drain(..words.len().min(if takes_value { 2 } else { 1 }));
                }
            }
            "time" | "command" | "exec" | "nohup" => {
                words.remove(0);
                while name == "time" && is_flag(&words, 0) {
                    words.remove(0);
                }
            }
            "sudo" => {
                words.remove(0);
                while is_flag(&words, 0) {
                    let takes_value = matches!(words[0].as_str(), "-u" | "-g" | "-C" | "-h");
                    words.drain(..words.len().min(if takes_value { 2 } else { 1 }));
                }
            }
            "timeout" => {
                words.remove(0);
                while is_flag(&words, 0) {
                    let takes_value = matches!(words[0].as_str(), "-s" | "-k");
                    words.drain(..words.len().min(if takes_value { 2 } else { 1 }));
                }
                if words.first().is_some_and(|word| DURATION_RE.is_match(word)) {
                    words.remove(0);
                }
            }
            _ => return (words, assigned),
        }
    }
}

#[derive(Clone, Debug)]
struct ShellState {
    working_dir: String,
    env: Vec<(String, String)>,
    pipefail: bool,
    errexit: bool,
}

fn set_env(env: &mut Vec<(String, String)>, name: &str, value: &str) {
    env.retain(|(existing, _)| existing != name);
    env.push((name.to_string(), value.to_string()));
}

fn normalize_path_segments(joined: &str) -> String {
    let absolute = joined.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in joined.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if segments.last().is_some_and(|last| *last != ".." && *last != "~") {
                    segments.pop();
                } else if !absolute {
                    segments.push("..");
                }
            }
            other => segments.push(other),
        }
    }
    let body = segments.join("/");
    match (absolute, body.is_empty()) {
        (true, _) => format!("/{body}"),
        (false, true) => ".".to_string(),
        (false, false) => body,
    }
}

fn relative_to_root(path: &str, root: &str) -> String {
    let root = root.trim_end_matches('/');
    if root.is_empty() || !path.starts_with('/') {
        return path.to_string();
    }
    if path == root {
        return ".".to_string();
    }
    match path.strip_prefix(root) {
        Some(rest) if rest.starts_with('/') => rest.trim_start_matches('/').to_string(),
        _ => path.to_string(),
    }
}

fn change_directory(current: &str, target: &str, root: &str) -> String {
    if target == "-" || target.is_empty() {
        return "?".to_string();
    }
    if target.starts_with('~') || target.starts_with('$') {
        return normalize_path_segments(target);
    }
    if target.starts_with('/') {
        return relative_to_root(&normalize_path_segments(target), root);
    }
    let base = if current == "." { String::new() } else { current.to_string() };
    let joined = if base.is_empty() { target.to_string() } else { format!("{base}/{target}") };
    relative_to_root(&normalize_path_segments(&joined), root)
}

fn normalize_argument(word: &str, root: &str) -> String {
    let relativize = |value: &str| -> String {
        if value.contains("://") || value.contains(char::is_whitespace) {
            return value.to_string();
        }
        let stripped = value.strip_prefix("./").filter(|rest| !rest.is_empty()).unwrap_or(value);
        if stripped.starts_with('/') {
            relative_to_root(&normalize_path_segments(stripped), root)
        } else {
            stripped.to_string()
        }
    };
    if word.starts_with('-') {
        return match word.split_once('=') {
            Some((flag, value)) => format!("{flag}={}", relativize(value)),
            None => word.to_string(),
        };
    }
    relativize(word)
}

fn render_word(word: &str) -> String {
    if word.is_empty() || word.contains(char::is_whitespace) {
        format!("'{}'", word.replace('\'', "'\\''"))
    } else {
        word.to_string()
    }
}

#[derive(Clone, Debug)]
struct StageCheck {
    normalized: String,
    working_dir: String,
    env: Vec<(String, String)>,
    filtered: bool,
    selecting_environment: bool,
    swallowed: bool,
}

struct ProgramMatch {
    program: String,
    consumed: usize,
}

const NPM_LIKE: [&str; 4] = ["npm", "pnpm", "yarn", "bun"];

fn is_check_script(name: &str) -> bool {
    static SCRIPT_RE: LazyLock<Regex> =
        LazyLock::new(|| rx(r"^(?:test|tests|lint|typecheck|type-check|check|build|ci|verify|e2e)(?::[\w:.-]+)?$"));
    SCRIPT_RE.is_match(name)
}

fn skip_runner_prefix(words: &[String]) -> usize {
    let name = basename(&words[0]);
    let second = words.get(1).map(|word| word.as_str());
    match (name, second) {
        ("uv" | "poetry" | "pipenv" | "pdm" | "rye" | "hatch", Some("run")) => 2,
        ("bundle", Some("exec")) => 2,
        ("pnpm", Some("exec" | "dlx")) | ("yarn", Some("exec")) => 2,
        ("npx" | "bunx" | "pnpx", _) => 1,
        _ => 0,
    }
}

fn python_module(words: &[String]) -> Option<usize> {
    let name = basename(&words[0]);
    if !(name == "python" || name == "python3" || name == "py" || name.starts_with("python3.")) {
        return None;
    }
    let flag = words.iter().position(|word| word == "-m")?;
    Some(flag + 1).filter(|at| *at < words.len())
}

fn first_non_flag<'a>(args: &[&'a str]) -> Option<(usize, &'a str)> {
    args.iter().position(|arg| !arg.starts_with('-') && !arg.starts_with('+')).map(|at| (at, args[at]))
}

fn match_program(words: &[String]) -> Option<ProgramMatch> {
    let skip = skip_runner_prefix(words);
    let words = &words[skip..];
    if words.is_empty() {
        return None;
    }
    if let Some(at) = python_module(words) {
        let module = basename(&words[at]);
        return matches!(module, "pytest" | "mypy" | "ruff" | "unittest" | "flake8" | "pylint" | "pyright" | "tox" | "nox")
            .then(|| ProgramMatch { program: module.to_string(), consumed: skip + at + 1 });
    }
    let name = basename(&words[0]).to_string();
    let name = name.strip_suffix(".exe").unwrap_or(&name).to_string();
    let rest: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    let program_with_sub = |sub: &str, at: usize| ProgramMatch { program: format!("{name} {sub}"), consumed: skip + 1 + at + 1 };
    match name.as_str() {
        "cargo" => {
            let (at, sub) = first_non_flag(&rest)?;
            matches!(sub, "test" | "check" | "clippy" | "build" | "nextest" | "t").then(|| program_with_sub(sub, at))
        }
        "go" => {
            let (at, sub) = first_non_flag(&rest)?;
            matches!(sub, "test" | "vet" | "build").then(|| program_with_sub(sub, at))
        }
        "swift" | "dotnet" | "deno" | "bazel" | "zig" | "rake" | "composer" => {
            let (at, sub) = first_non_flag(&rest)?;
            let accepted: &[&str] = match name.as_str() {
                "deno" => &["test", "check", "lint"],
                "zig" => &["build", "test"],
                "rake" => &["test", "spec"],
                "composer" => &["test"],
                _ => &["test", "build"],
            };
            accepted.contains(&sub).then(|| program_with_sub(sub, at))
        }
        "pytest" | "py.test" => Some(ProgramMatch { program: "pytest".to_string(), consumed: skip + 1 }),
        "tsc" | "mypy" | "eslint" | "jest" | "vitest" | "mocha" | "rspec" | "phpunit" | "pylint" | "flake8" | "pyright" | "tox"
        | "nox" | "ctest" | "shellcheck" | "cypress" => Some(ProgramMatch { program: name.clone(), consumed: skip + 1 }),
        "ruff" => match first_non_flag(&rest) {
            Some((at, "check")) => Some(program_with_sub("check", at)),
            Some((_, "format" | "rule" | "config" | "linter" | "clean" | "server" | "version" | "help" | "analyze")) => None,
            _ => Some(ProgramMatch { program: "ruff check".to_string(), consumed: skip + 1 }),
        },
        "playwright" => {
            let (at, sub) = first_non_flag(&rest)?;
            (sub == "test").then(|| program_with_sub(sub, at))
        }
        "mvn" | "mvnw" | "gradle" | "gradlew" | "make" | "gmake" | "just" | "ninja" => {
            let accepted: &[&str] = match name.as_str() {
                "mvn" | "mvnw" => &["test", "verify", "package", "compile"],
                "gradle" | "gradlew" => &["test", "check", "build"],
                _ => &["test", "tests", "check", "lint", "ci", "verify"],
            };
            rest.iter().any(|arg| accepted.contains(arg)).then(|| ProgramMatch { program: name.clone(), consumed: skip + 1 })
        }
        other if NPM_LIKE.contains(&other) => {
            let (at, sub) = first_non_flag(&rest)?;
            if matches!(sub, "test" | "t") {
                return Some(ProgramMatch { program: format!("{other} test"), consumed: skip + 1 + at + 1 });
            }
            if sub == "run" || sub == "run-script" {
                let script = rest.get(at + 1)?;
                return is_check_script(script).then(|| ProgramMatch { program: format!("{other} {script}"), consumed: skip + 1 + at + 2 });
            }
            (is_check_script(sub) && other == "yarn").then(|| ProgramMatch { program: format!("{other} {sub}"), consumed: skip + 1 + at + 1 })
        }
        _ => None,
    }
}

static TEST_NARROWING_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\bnot\b"));

fn narrows_tests(arguments: &[String]) -> bool {
    const VALUE_FLAGS: [&str; 18] = [
        "--skip",
        "--exclude",
        "--exclude-pattern",
        "--deselect",
        "--ignore",
        "--ignore-glob",
        "--ignored",
        "--lf",
        "--last-failed",
        "--no-run",
        "--list",
        "--collect-only",
        "--co",
        "--dry-run",
        "--exit-zero",
        "--passWithNoTests",
        "--testPathIgnorePatterns",
        "--grep-invert",
    ];
    const EXACT_ONLY: [&str; 5] = ["-skip", "--onlyChanged", "--changedSince", "--findRelatedTests", "--no-tests=pass"];
    let mut iter = arguments.iter().peekable();
    while let Some(argument) = iter.next() {
        let name = argument.split_once('=').map(|(flag, _)| flag).unwrap_or(argument);
        if VALUE_FLAGS.contains(&name) || EXACT_ONLY.contains(&argument.as_str()) || EXACT_ONLY.contains(&name) {
            return true;
        }
        if matches!(argument.as_str(), "-k" | "-m" | "--keyword" | "--markers") {
            if iter.peek().is_some_and(|value| TEST_NARROWING_VALUE_RE.is_match(value)) {
                return true;
            }
        } else if (argument.starts_with("-k") || argument.starts_with("-m")) && argument.len() > 2 && !argument.starts_with("--") {
            if TEST_NARROWING_VALUE_RE.is_match(&argument[2..]) {
                return true;
            }
        } else if let Some(value) = argument.strip_prefix("--keyword=").or_else(|| argument.strip_prefix("--markers=")) {
            if TEST_NARROWING_VALUE_RE.is_match(value) {
                return true;
            }
        }
    }
    false
}

fn identify_stage(words: &[String], state: &ShellState, root: &str, swallowed_by_pipe: bool) -> Option<StageCheck> {
    if words.is_empty() {
        return None;
    }
    let matched = match_program(words)?;
    let skip = skip_runner_prefix(words);
    let consumed = matched.consumed.min(words.len());
    let program_end = consumed.max(skip);
    let arguments: Vec<String> = words[program_end..].iter().map(|word| normalize_argument(word, root)).collect();
    let mut normalized_words: Vec<String> = vec![matched.program.clone()];
    if let Some(toolchain) = words[skip..program_end].iter().find(|word| word.starts_with('+')) {
        normalized_words.insert(1, toolchain.clone());
    }
    normalized_words.extend(arguments.iter().map(|argument| render_word(argument)));
    let mut remembered_env: Vec<(String, String)> =
        state.env.iter().filter(|(name, _)| !HARMLESS_ENV.contains(&name.as_str())).cloned().collect();
    remembered_env.sort();
    let selecting_environment = remembered_env.iter().any(|(name, _)| SELECTING_ENV_RE.is_match(name));
    Some(StageCheck {
        normalized: normalized_words.join(" "),
        working_dir: state.working_dir.clone(),
        env: remembered_env,
        filtered: narrows_tests(&arguments),
        selecting_environment,
        swallowed: swallowed_by_pipe,
    })
}

enum Item {
    Check(Box<StageCheck>, bool),
    Connector(Connector),
}

fn shell_flags(arguments: &[String]) -> (bool, bool) {
    let mut pipefail = false;
    let mut errexit = false;
    for (index, argument) in arguments.iter().enumerate() {
        if !argument.starts_with('-') || argument.starts_with("--") || argument.len() < 2 {
            continue;
        }
        let flags = &argument[1..];
        if flags.contains('e') {
            errexit = true;
        }
        if flags.ends_with('o') {
            match arguments.get(index + 1).map(String::as_str) {
                Some("pipefail") => pipefail = true,
                Some("errexit") => errexit = true,
                _ => {}
            }
        }
    }
    (pipefail, errexit)
}

fn inner_script(words: &[String]) -> Option<String> {
    let name = basename(words.first()?);
    if !SHELL_NAMES.contains(&name) {
        return None;
    }
    let flag_index = words.iter().skip(1).position(|word| word.starts_with('-') && word.len() > 1 && !word.starts_with("--") && word[1..].contains('c'))? + 1;
    words.get(flag_index + 1).cloned()
}

fn analyze_script(script: &str, state: &mut ShellState, root: &str, tail: Connector, nested_in_pipe: bool, items: &mut Vec<Item>) {
    let pipelines = parse_pipelines(script);
    let count = pipelines.len();
    for (position, pipeline) in pipelines.into_iter().enumerate() {
        let connector = if position + 1 == count && pipeline.connector == Connector::End { tail } else { pipeline.connector };
        let stage_count = pipeline.stages.len();
        for (stage_index, stage) in pipeline.stages.into_iter().enumerate() {
            let words = strip_redirections(stage);
            let (words, assigned) = strip_wrappers(words);
            let swallowed_by_pipe = (nested_in_pipe || stage_index + 1 < stage_count) && !state.pipefail;
            if words.is_empty() {
                if stage_count == 1 {
                    for (name, value) in assigned {
                        set_env(&mut state.env, &name, &value);
                    }
                }
                continue;
            }
            let program = basename(&words[0]).to_string();
            let standalone = stage_count == 1;
            match program.as_str() {
                "cd" | "pushd" if standalone => {
                    let target = words.get(1).map(String::as_str).unwrap_or("");
                    state.working_dir = change_directory(&state.working_dir, target, root);
                    continue;
                }
                "popd" if standalone => {
                    state.working_dir = "?".to_string();
                    continue;
                }
                "export" if standalone => {
                    for word in &words[1..] {
                        if let Some(caps) = ENV_ASSIGNMENT_RE.captures(word) {
                            set_env(&mut state.env, &caps[1], &caps[2]);
                        }
                    }
                    continue;
                }
                "unset" if standalone => {
                    for word in &words[1..] {
                        state.env.retain(|(name, _)| name != word);
                    }
                    continue;
                }
                "set" if standalone => {
                    let (pipefail, errexit) = shell_flags(&words[1..]);
                    state.pipefail |= pipefail;
                    state.errexit |= errexit;
                    continue;
                }
                "true" | ":" | "source" | "." => continue,
                _ => {}
            }
            let mut stage_state = state.clone();
            for (name, value) in &assigned {
                set_env(&mut stage_state.env, name, value);
            }
            if let Some(script) = inner_script(&words) {
                let (pipefail, errexit) = shell_flags(&words[1..]);
                stage_state.pipefail |= pipefail;
                stage_state.errexit |= errexit;
                let inner_tail = if stage_index + 1 == stage_count { connector } else { Connector::Semicolon };
                analyze_script(&script, &mut stage_state, root, inner_tail, swallowed_by_pipe, items);
                continue;
            }
            if let Some(check) = identify_stage(&words, &stage_state, root, swallowed_by_pipe) {
                items.push(Item::Check(Box::new(check), stage_state.errexit));
            }
        }
        items.push(Item::Connector(connector));
    }
}

struct Analysis {
    checks: Vec<StageCheck>,
}

impl Analysis {
    fn identity(&self) -> CheckIdentity {
        let normalized = self.checks.iter().map(|check| check.normalized.clone()).collect::<Vec<_>>().join(" && ");
        let mut env: Vec<(String, String)> = Vec::new();
        for check in &self.checks {
            for pair in &check.env {
                if !env.contains(pair) {
                    env.push(pair.clone());
                }
            }
        }
        env.sort();
        CheckIdentity {
            normalized,
            scope: CheckScope { working_dirs: self.checks.iter().map(|check| check.working_dir.clone()).collect(), env },
        }
    }
}

fn analyze_command(command: &str, workspace_root: &str) -> Analysis {
    let mut state = ShellState { working_dir: ".".to_string(), env: Vec::new(), pipefail: false, errexit: false };
    let mut items: Vec<Item> = Vec::new();
    analyze_script(command, &mut state, workspace_root, Connector::End, false, &mut items);
    let mut checks = Vec::new();
    for (position, item) in items.iter().enumerate() {
        let Item::Check(check, errexit) = item else { continue };
        let later_hides_status = items[position + 1..].iter().any(|later| match later {
            Item::Connector(Connector::Or | Connector::Background) => true,
            Item::Connector(Connector::Semicolon) => !*errexit,
            _ => false,
        });
        let mut resolved = (**check).clone();
        resolved.swallowed |= later_hides_status;
        checks.push(resolved);
    }
    Analysis { checks }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(command: &str, status: &str, output: &str) -> CheckRun {
        evaluate(&CommandRun { command, status, output, workspace_root: "" })
    }

    fn passes(command: &str) -> CheckRun {
        run(command, "completed", "test result: ok. 3 passed; 0 failed")
    }

    fn normalized(command: &str) -> String {
        identify(command, "").unwrap_or_else(|| panic!("not a check: {command}")).normalized
    }

    #[test]
    fn wrappers_environment_and_redirections_do_not_change_the_identity() {
        let variants = [
            "cargo test --locked",
            "CARGO_TARGET_DIR=/tmp/target-x CARGO_BUILD_JOBS=4 nice -n 10 cargo test --locked",
            "/usr/local/bin/cargo test --locked > /tmp/out.log 2>&1",
            "bash -lc 'env RUST_LOG=debug cargo test --locked'",
            "time timeout 600 cargo test --locked",
        ];
        for variant in variants {
            let identity = identify(variant, "").unwrap();
            assert_eq!(identity.normalized, "cargo test --locked", "variant: {variant}");
            assert_eq!(identity.scope.working_dirs, vec!["."], "variant: {variant}");
            assert!(identity.scope.env.is_empty(), "variant: {variant}");
        }
    }

    #[test]
    fn non_checks_are_not_checks() {
        for command in ["ls -la", "python build.py", "git status", "cargo add serde", "npm install", "cd src && cat file", "echo cargo test"] {
            assert_eq!(passes(command), CheckRun::NotACheck, "{command}");
        }
    }

    #[test]
    fn the_known_check_programs_are_recognised() {
        for command in [
            "cargo test", "cargo check --all-targets", "cargo clippy -- -D warnings", "cargo build", "cargo +nightly test", "go test ./...",
            "go vet ./...", "pytest -q", "python -m pytest tests", "uv run pytest", "npm test", "npm run test", "pnpm run lint", "yarn test",
            "tsc --noEmit", "mypy src", "ruff check .", "ruff .", "eslint src", "jest", "vitest run", "make test", "npx vitest",
        ] {
            assert!(matches!(passes(command), CheckRun::Passed { .. }), "{command}");
        }
        assert_eq!(passes("ruff format ."), CheckRun::NotACheck);
        assert_eq!(normalized("python3 -m pytest tests/a.py"), "pytest tests/a.py");
        assert_eq!(normalized("npm run test"), "npm test");
    }

    #[test]
    fn working_directory_and_relative_paths_are_part_of_the_identity() {
        let service_a = identify("cd svc-a && go test ./...", "").unwrap();
        let service_b = identify("cd svc-b && go test ./...", "").unwrap();
        assert_eq!(service_a.normalized, service_b.normalized);
        assert_ne!(service_a, service_b);
        assert_eq!(service_a.scope.working_dirs, vec!["svc-a"]);
        assert_ne!(normalized("go test ./a/..."), normalized("go test ./b/..."));
        assert_ne!(normalized("cargo test --manifest-path a/Cargo.toml"), normalized("cargo test --manifest-path b/Cargo.toml"));
        assert_ne!(normalized("pytest tests/a.py"), normalized("pytest tests/b.py"));
        assert_ne!(
            normalized("pytest /home/user/repo/tests/a.py"),
            normalized("pytest /home/user/other/tests/a.py"),
        );
        assert_eq!(identify("cd /work/demo && cargo test", "/work/demo"), identify("cargo test", "/work/demo"));
        assert_eq!(identify("cd /work/demo/svc && cargo test", "/work/demo"), identify("cd svc && cargo test", "/work/demo"));
        assert_ne!(identify("cd /elsewhere && cargo test", "/work/demo"), identify("cargo test", "/work/demo"));
        assert_eq!(identify("cd a && cd ../b && cargo test", "").unwrap().scope.working_dirs, vec!["b"]);
    }

    #[test]
    fn environment_that_changes_semantics_is_remembered() {
        let plain = identify("cargo test", "").unwrap();
        let flagged = identify("RUSTFLAGS=-Awarnings cargo test", "").unwrap();
        assert_ne!(plain, flagged);
        assert_eq!(flagged.scope.env, vec![("RUSTFLAGS".to_string(), "-Awarnings".to_string())]);
        assert_eq!(plain, identify("RUST_LOG=debug CARGO_TARGET_DIR=/tmp/x cargo test", "").unwrap());
        assert_eq!(flagged, identify("export RUSTFLAGS=-Awarnings; cargo test", "").unwrap());
    }

    #[test]
    fn swallowed_failure_is_unproven() {
        for command in [
            "cargo test || true",
            "cargo test; true",
            "cargo test || :",
            "cargo test &",
            "cargo test 2>&1 | tail -20",
            "cargo test | grep -v warning",
            "cargo test --locked; echo done",
            "cargo test && echo ok || echo bad",
            "bash -c 'cargo test || true'",
            "cargo test 2>&1 | tee build.log",
            "cargo test&",
        ] {
            assert_eq!(passes(command), CheckRun::Unproven(Unproven::FailureSwallowed), "{command}");
        }
    }

    #[test]
    fn faithful_exit_status_is_provable() {
        for command in [
            "cargo test && cargo clippy",
            "cargo test > out.log 2>&1",
            "set -o pipefail; cargo test 2>&1 | tail -20",
            "set -eo pipefail && cargo test | tail",
            "bash -o pipefail -c 'cargo test | tail -5'",
            "set -e; cargo test; echo done",
            "cd svc; cargo test",
            "export FOO=1; cargo test",
        ] {
            assert!(matches!(passes(command), CheckRun::Passed { .. }), "{command}");
        }
    }

    #[test]
    fn status_must_be_exactly_completed() {
        for status in ["cancelled", "in_progress", "", "timed_out", "declined"] {
            assert_eq!(
                run("cargo test", status, "test result: ok"),
                CheckRun::Unproven(Unproven::StatusNotCompleted(status.to_string())),
                "{status}"
            );
        }
        assert_eq!(run("cargo test", "failed", "test result: FAILED"), CheckRun::Failed);
        assert_eq!(run("ls", "failed", "boom"), CheckRun::NotACheck);
    }

    #[test]
    fn filters_that_skip_tests_are_unproven() {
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
            "cargo test --no-run",
            "ruff check . --exit-zero",
            "jest --onlyChanged",
        ] {
            assert_eq!(passes(command), CheckRun::Unproven(Unproven::TestsFiltered), "{command}");
        }
        assert!(matches!(passes("pytest -k parser"), CheckRun::Passed { .. }));
    }

    #[test]
    fn environment_that_selects_tests_is_unproven() {
        for command in ["PYTEST_ADDOPTS='-k nothing' pytest", "GOFLAGS=-run=X go test ./...", "SKIP_SLOW=1 cargo test", "export PYTEST_ADDOPTS=-x; pytest"] {
            assert_eq!(passes(command), CheckRun::Unproven(Unproven::TestSelectingEnvironment), "{command}");
        }
    }

    #[test]
    fn output_with_failure_markers_is_unproven() {
        for output in [
            "test foo ... FAILED\ntest result: FAILED. 1 failed",
            "error[E0599]: no method",
            "src/a.ts(1,2): error TS2322: bad",
            "--- FAIL: TestX (0.00s)",
            "FAIL\tgithub.com/x/y\t0.1s",
            "=== 2 failed, 3 passed ===",
            "thread 'main' panicked at src/lib.rs:1",
            "error: could not compile `x`",
        ] {
            assert_eq!(run("cargo test", "completed", output), CheckRun::Unproven(Unproven::OutputShowsFailure), "{output}");
        }
        assert!(matches!(run("cargo test", "completed", "test result: ok. 12 passed; 0 failed; 0 ignored"), CheckRun::Passed { .. }));
        assert!(matches!(run("tsc --noEmit", "completed", ""), CheckRun::Passed { .. }));
    }

    #[test]
    fn truncated_output_needs_a_success_marker() {
        assert_eq!(
            run("cargo test", "completed", "running 400 tests\n... [output truncated]"),
            CheckRun::Unproven(Unproven::OutputTruncated)
        );
        assert!(matches!(
            run("cargo test", "completed", "[output truncated]\ntest result: ok. 400 passed; 0 failed"),
            CheckRun::Passed { .. }
        ));
    }

    #[test]
    fn heredoc_bodies_are_not_commands() {
        let command = "git apply <<'EOF'\ncargo test\nEOF";
        assert_eq!(passes(command), CheckRun::NotACheck);
    }

    #[test]
    fn command_is_read_from_plain_and_json_chunk_input() {
        let plain = "[command_execution] (failed)\nInput: cargo test --locked\nOutput: boom";
        assert_eq!(extract_command(plain).as_deref(), Some("cargo test --locked"));
        assert_eq!(parse_command_chunk(plain).unwrap().output, "boom");
        let json_input = "[command_execution] (failed)\nInput: {\"command\":\"cargo test\",\"description\":\"run\"}\nOutput: boom";
        assert_eq!(extract_command(json_input).as_deref(), Some("cargo test"));
        let truncated = "[command_execution] (failed)\nInput: {\"command\":\"cargo test \\\"x\\\"\",\"description\":\"run th";
        assert_eq!(extract_command(truncated).as_deref(), Some("cargo test \"x\""));
        assert_eq!(extract_command("[error]\nOutput: boom"), None);
    }

    #[test]
    fn identity_key_combines_scope_and_command() {
        let identity = identify("cd svc && cargo test", "").unwrap();
        assert_eq!(identity.key(), check_key(&identity.normalized, &identity.scope.describe()));
        assert_ne!(identity.key(), identify("cargo test", "").unwrap().key());
    }
}
