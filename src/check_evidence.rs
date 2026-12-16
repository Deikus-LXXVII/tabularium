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
    UnsupportedShape,
    TestsFiltered,
    TestSelectingEnvironment,
    OutputTruncated,
    MissingSummary,
}

impl Unproven {
    pub fn describe(&self) -> String {
        match self {
            Unproven::StatusNotCompleted(status) => format!("status is '{status}', not 'completed'"),
            Unproven::UnsupportedShape => "the command line is more than one plain check command".to_string(),
            Unproven::TestsFiltered => "arguments skip, exclude or narrow the tests".to_string(),
            Unproven::TestSelectingEnvironment => "an environment variable selects, skips or redirects tests".to_string(),
            Unproven::OutputTruncated => "the output is cut short".to_string(),
            Unproven::MissingSummary => "the output has no complete success summary or exit code".to_string(),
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
    pub fn shows_failure(&self) -> bool {
        matches!(self, CheckRun::Failed)
    }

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
    let (plain, has_fallback_connector) = match command_shape(run.command, run.workspace_root) {
        Shape::NotACheck => return CheckRun::NotACheck,
        Shape::Plain(check) => (Some(check), false),
        Shape::Compound { has_fallback_connector } => (None, has_fallback_connector),
    };
    if !matches!(run.status, "completed" | "failed") {
        return CheckRun::Unproven(Unproven::StatusNotCompleted(run.status.to_string()));
    }
    let output = ParsedOutput::read(run.output);
    let tool = plain.as_ref().map(|check| check.tool);
    if output.shows_failure(tool) {
        return CheckRun::Failed;
    }
    let exit_failed = run.status == "failed" || output.exit_code.is_some_and(|code| code != 0);
    if exit_failed {
        return if has_fallback_connector { CheckRun::Unproven(Unproven::UnsupportedShape) } else { CheckRun::Failed };
    }
    let Some(check) = plain else {
        return CheckRun::Unproven(Unproven::UnsupportedShape);
    };
    if check.filtered {
        return CheckRun::Unproven(Unproven::TestsFiltered);
    }
    if check.selecting_environment {
        return CheckRun::Unproven(Unproven::TestSelectingEnvironment);
    }
    if run.output.trim().is_empty() {
        return CheckRun::Unproven(Unproven::MissingSummary);
    }
    if TRUNCATION_RE.is_match(run.output) {
        return CheckRun::Unproven(Unproven::OutputTruncated);
    }
    if !check.proves_success(&output) {
        return CheckRun::Unproven(Unproven::MissingSummary);
    }
    CheckRun::Passed { normalized: check.normalized, scope: CheckScope { working_dirs: vec![check.working_dir], env: check.env } }
}

pub fn identify(command: &str, workspace_root: &str) -> Option<CheckIdentity> {
    match command_shape(command, workspace_root) {
        Shape::NotACheck => None,
        Shape::Plain(check) => {
            Some(CheckIdentity { normalized: check.normalized, scope: CheckScope { working_dirs: vec![check.working_dir], env: check.env } })
        }
        Shape::Compound { .. } => {
            Some(CheckIdentity { normalized: command.split_whitespace().collect::<Vec<_>>().join(" "), scope: CheckScope::default() })
        }
    }
}

pub fn parse_command_chunk(chunk_text: &str) -> Option<CommandChunk> {
    let start = chunk_text.find("\nInput: ")? + "\nInput: ".len();
    let rest = &chunk_text[start..];
    let (input, output) = match rest.find("\nOutput: ") {
        Some(at) => (&rest[..at], rest[at + "\nOutput: ".len()..].to_string()),
        None => (without_summary_line(rest), String::new()),
    };
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    let command = command_from_input(input)?;
    Some(CommandChunk { command, output })
}

pub fn extract_command(chunk_text: &str) -> Option<String> {
    parse_command_chunk(chunk_text).map(|chunk| chunk.command)
}

fn without_summary_line(rest: &str) -> &str {
    let first_line = |text: &str| text.lines().next().unwrap_or("").to_string();
    let mut search_end = rest.len();
    while let Some(at) = rest[..search_end].rfind("\n$ ") {
        let (input, summary) = (&rest[..at], &rest[at + "\n$ ".len()..]);
        if !summary.is_empty() && (input.starts_with(summary) || first_line(input) == first_line(summary)) {
            return input;
        }
        search_end = at;
    }
    rest
}

fn shell_quote(word: &str) -> String {
    let plain = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "_./:=@%+,-".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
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
                Some(Value::Array(parts)) => return Some(parts.iter().filter_map(Value::as_str).map(shell_quote).collect::<Vec<_>>().join(" ")),
                _ => {}
            }
        }
        return None;
    }
    COMMAND_FIELD_RE.captures(input).map(|caps| unescape_json_fragment(&caps[1]))
}

static HARD_FAILURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)(?:\bexit(?:ed)?(?:\s+with)?\s+(?:code|status)\s*[:=]?\s*-?[1-9][0-9]*\b|",
        r"\bpanicked at\b|\bsegmentation fault\b|\btimed out\b)"
    ))
});

static FAILURE_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?m)(?:\bFAILED\b|\berror\[E?\w+\]|\berror TS\d+|--- FAIL|^FAIL\b|\tFAIL\b|FAIL\t|\b[1-9]\d* (?:failed|failing|errors?)\b|",
        r"\berror: could not compile|\bnpm ERR!|Traceback \(most recent call last\)|\bAssertionError\b|",
        r"^failures:\s*$|\berror: test failed|\bcommand not found\b|: error:|^\s*error(?:\[[^\]]*\])?:|",
        r"✖ [1-9][0-9]* problems?|BUILD FAIL(?:ED|URE)|^\[ERROR\]|\bsignal: \d+|\bSIGSEGV\b|\bSIGABRT\b|",
        r"process didn't exit successfully|^panic: )"
    ))
});

static PYTEST_ERROR_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"\bERROR\b"));

static TRUNCATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)(?:\[\+[0-9]+ chars?\]|\[[^\]\n]*truncated[^\]\n]*\]|\[\s*\.\.\.\s*\]|(?:\.\.\.|…)\s*[0-9]+ (?:more )?(?:lines|tokens)\b)")
});

static EXIT_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"^(?:Duration: [0-9hms. ]+\n)?Command exited with code (-?[0-9]+)\.(?:\n\n(?:Command output:\n?|No output from the command\.?))?"));

struct ParsedOutput<'a> {
    exit_code: Option<i64>,
    body: &'a str,
}

impl<'a> ParsedOutput<'a> {
    fn read(output: &'a str) -> Self {
        match EXIT_HEADER_RE.captures(output) {
            Some(caps) => {
                let header = caps.get(0).map_or(0, |found| found.end());
                ParsedOutput { exit_code: caps[1].parse().ok(), body: &output[header..] }
            }
            None => ParsedOutput { exit_code: None, body: output },
        }
    }

    fn shows_failure(&self, tool: Option<Tool>) -> bool {
        HARD_FAILURE_RE.is_match(self.body)
            || FAILURE_MARKER_RE.is_match(self.body)
            || (tool == Some(Tool::Pytest) && PYTEST_ERROR_RE.is_match(self.body))
    }

}

fn last_line(body: &str) -> &str {
    body.lines().rev().map(str::trim).find(|line| !line.is_empty()).unwrap_or("")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    CargoTest,
    CargoBuild,
    Pytest,
    GoTest,
    ExitCodeOnly,
}

impl Tool {
    fn of(program: &str) -> Self {
        match program {
            "cargo test" | "cargo t" => Tool::CargoTest,
            "cargo check" | "cargo clippy" | "cargo build" => Tool::CargoBuild,
            "pytest" => Tool::Pytest,
            "go test" => Tool::GoTest,
            _ => Tool::ExitCodeOnly,
        }
    }
}

static RUNNING_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?m)^running ([0-9]+) tests?\s*$"));
static TEST_RESULT_LINE_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?m)^test result: .*$"));
static TEST_RESULT_OK_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"^test result: ok\. ([0-9]+) passed; 0 failed",
        r"(?:; ([0-9]+) ignored(?:; ([0-9]+) measured(?:; [0-9]+ filtered out(?:; finished in [0-9.]+s)?)?)?)?$"
    ))
});
static PYTEST_SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"^(?:=+ )?([0-9]+) passed(?:, [0-9]+ (?:skipped|warnings?))* in [0-9.]+s(?: \([0-9:]+\))?(?: =+)?$")
});
static GO_PACKAGE_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^(ok|FAIL|\?)\s"));
static GO_COMPLETE_PACKAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"^(?:ok\s+\S+\s+(?:[0-9.]+s|\(cached\))(?:\s+coverage: .*)?(?:\s+\[no tests to run\])?|\?\s+\S+\s+\[no test files\])$")
});
static CARGO_FINISHED_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^Finished\b"));
static CARGO_WARNING_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?m)^\s*warning:"));

fn cargo_test_summary_is_complete(body: &str) -> bool {
    let headers: Vec<u64> = RUNNING_HEADER_RE.captures_iter(body).filter_map(|caps| caps[1].parse().ok()).collect();
    let results: Vec<&str> = TEST_RESULT_LINE_RE.find_iter(body).map(|found| found.as_str().trim_end()).collect();
    if results.is_empty() || (!headers.is_empty() && headers.len() != results.len()) || results.last() != Some(&last_line(body)) {
        return false;
    }
    let mut ran_any_test = false;
    for (position, result) in results.iter().enumerate() {
        let Some(caps) = TEST_RESULT_OK_RE.captures(result) else { return false };
        let counted: u64 = (1..=3).filter_map(|group| caps.get(group)).filter_map(|found| found.as_str().parse::<u64>().ok()).sum();
        if headers.get(position).is_some_and(|announced| *announced != counted) {
            return false;
        }
        ran_any_test |= counted > 0;
    }
    ran_any_test
}

fn cargo_build_summary_is_complete(body: &str, denies_warnings: bool) -> bool {
    let last = last_line(body);
    CARGO_FINISHED_RE.is_match(last) && !(denies_warnings && CARGO_WARNING_RE.is_match(body))
}

fn pytest_summary_is_complete(body: &str) -> bool {
    let last = last_line(body);
    PYTEST_SUMMARY_RE.captures(last).and_then(|caps| caps[1].parse::<u64>().ok()).is_some_and(|passed| passed > 0)
}

fn go_test_summary_is_complete(body: &str) -> bool {
    let package_lines: Vec<&str> = body.lines().map(str::trim).filter(|line| GO_PACKAGE_RE.is_match(line)).collect();
    let ran_a_package = package_lines.iter().any(|line| line.starts_with("ok") && !line.contains("[no tests to run]"));
    let last = last_line(body);
    ran_a_package
        && package_lines.iter().all(|line| !line.starts_with("FAIL"))
        && package_lines.last() == Some(&last)
        && GO_COMPLETE_PACKAGE_RE.is_match(last)
}

fn denies_warnings(arguments: &[String]) -> bool {
    arguments.iter().enumerate().any(|(at, argument)| {
        matches!(argument.as_str(), "-Dwarnings" | "--deny=warnings" | "-D=warnings")
            || (matches!(argument.as_str(), "-D" | "--deny") && arguments.get(at + 1).is_some_and(|value| value == "warnings"))
    })
}

#[derive(Debug)]
enum Piece {
    Word(String),
    And,
}

fn tokenize_plain(command: &str) -> Option<Vec<Piece>> {
    let joined = command.replace("\\\n", " ");
    if joined.contains(['\n', '\r']) {
        return None;
    }
    let chars: Vec<char> = joined.chars().collect();
    let mut pieces = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        index += 1;
        if let Some(open) = quote {
            match ch {
                _ if ch == open => quote = None,
                '$' | '`' | '\\' if open == '"' => return None,
                _ => word.push(ch),
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            ' ' | '\t' => {
                if started {
                    pieces.push(Piece::Word(std::mem::take(&mut word)));
                    started = false;
                }
            }
            '&' if chars.get(index) == Some(&'&') => {
                if started {
                    pieces.push(Piece::Word(std::mem::take(&mut word)));
                    started = false;
                }
                pieces.push(Piece::And);
                index += 1;
            }
            '&' if word.ends_with('>') || chars.get(index) == Some(&'>') => {
                word.push('&');
                started = true;
            }
            ';' | '|' | '(' | ')' | '{' | '}' | '`' | '$' | '<' | '\\' | '&' | '!' => return None,
            '#' if !started => return None,
            other => {
                word.push(other);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        pieces.push(Piece::Word(word));
    }
    Some(pieces)
}

static REDIRECT_OPERATOR_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:[0-9]*|&)>>?$"));
static REDIRECT_WORD_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:[0-9]*|&)>>?.+$"));
static ENV_ASSIGNMENT_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$"));
static SELECTING_ENV_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)^(?:PYTEST_ADDOPTS|PYTEST_PLUGINS|GOFLAGS|TEST_ARGS|TESTARGS|TEST_FILTER|TESTFILTER|TEST_PATTERN|JEST_ARGS|NEXTEST_.*|CARGO_TEST.*|",
        r"PATH|BASH_ENV|ENV|LD_.*|DYLD_.*|RUSTC|RUSTC_WRAPPER|RUSTC_WORKSPACE_WRAPPER|CARGO_BUILD_RUSTC.*|",
        r".*(?:^|_)(?:SKIP|DESELECT|EXCLUDE|IGNORE|IGNORED)(?:_|$).*)$"
    ))
});
static NICE_LEVEL_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^-?[0-9]+$"));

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

fn basename(word: &str) -> &str {
    let trimmed = word.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

fn without_trailing_redirections(words: &[String]) -> Option<Vec<String>> {
    let mut kept = Vec::new();
    let mut redirected = false;
    let mut iter = words.iter();
    while let Some(word) = iter.next() {
        if REDIRECT_OPERATOR_RE.is_match(word) {
            iter.next()?;
            redirected = true;
        } else if REDIRECT_WORD_RE.is_match(word) {
            redirected = true;
        } else if redirected {
            return None;
        } else {
            kept.push(word.clone());
        }
    }
    Some(kept)
}

fn priority_prefix_len(words: &[String]) -> usize {
    let mut at = 0;
    loop {
        match words.get(at).map(String::as_str) {
            Some("nice") => {
                at += 1;
                if words.get(at).is_some_and(|flag| flag == "-n") && words.get(at + 1).is_some_and(|level| NICE_LEVEL_RE.is_match(level)) {
                    at += 2;
                }
            }
            Some("ionice") => {
                at += 1;
                while words.get(at).is_some_and(|flag| flag == "-c" || flag == "-n") && words.get(at + 1).is_some_and(|level| NICE_LEVEL_RE.is_match(level)) {
                    at += 2;
                }
            }
            _ => return at,
        }
    }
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

fn change_directory(target: &str, root: &str) -> String {
    if target.is_empty() {
        return "?".to_string();
    }
    if target.starts_with('~') {
        return normalize_path_segments(target);
    }
    relative_to_root(&normalize_path_segments(target), root)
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

struct ProgramMatch {
    program: String,
    consumed: usize,
    leading: Vec<String>,
}

impl ProgramMatch {
    fn plain(program: impl Into<String>, consumed: usize) -> Self {
        Self { program: program.into(), consumed, leading: Vec::new() }
    }
}

const CARGO_VALUE_FLAGS: [&str; 16] = [
    "-C",
    "--config",
    "-Z",
    "--color",
    "--manifest-path",
    "--target-dir",
    "--target",
    "-F",
    "--features",
    "-p",
    "--package",
    "-j",
    "--jobs",
    "--profile",
    "--message-format",
    "--lockfile-path",
];
const JAVASCRIPT_VALUE_FLAGS: [&str; 12] =
    ["--prefix", "-C", "--dir", "--cwd", "--filter", "-F", "--workspace", "-w", "--registry", "--userconfig", "--cache", "--loglevel"];
const MAKE_VALUE_FLAGS: [&str; 16] = [
    "-C",
    "-f",
    "-I",
    "-o",
    "-W",
    "-E",
    "--directory",
    "--file",
    "--makefile",
    "--include-dir",
    "--old-file",
    "--assume-old",
    "--new-file",
    "--assume-new",
    "--what-if",
    "--eval",
];
const MAKE_OPTIONAL_NUMBER_FLAGS: [&str; 4] = ["-j", "--jobs", "-l", "--load-average"];
const MAVEN_VALUE_FLAGS: [&str; 8] = ["-f", "--file", "-pl", "--projects", "-P", "-s", "--settings", "-T"];
const GRADLE_VALUE_FLAGS: [&str; 10] =
    ["-p", "--project-dir", "-c", "--settings-file", "-b", "--build-file", "-g", "--gradle-user-home", "-I", "--init-script"];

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
    let mut index = 1;
    while index < words.len() {
        let word = words[index].as_str();
        if word == "--" || word == "-" || !word.starts_with('-') {
            return None;
        }
        let cluster = &word[1..];
        if !word.starts_with("--") && cluster.chars().all(|c| c.is_ascii_alphabetic()) {
            match cluster.chars().last() {
                Some('m') => return Some(index + 1).filter(|at| *at < words.len()),
                Some('c') => return None,
                Some('W' | 'X' | 'Q') => {
                    index += 2;
                    continue;
                }
                _ => {}
            }
        }
        index += 1;
    }
    None
}

fn consumes_value(arg: &str, next: Option<&&str>, value_flags: &[&str], optional_number_flags: &[&str]) -> usize {
    if arg.contains('=') {
        return 1;
    }
    if value_flags.contains(&arg) {
        return 2;
    }
    if optional_number_flags.contains(&arg) && next.is_some_and(|value| value.chars().all(|c| c.is_ascii_digit() || c == '.') && !value.is_empty()) {
        return 2;
    }
    1
}

fn first_positional<'a>(args: &[&'a str], value_flags: &[&str], optional_number_flags: &[&str]) -> Option<(usize, &'a str)> {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if arg.starts_with('-') || arg.starts_with('+') {
            index += consumes_value(arg, args.get(index + 1), value_flags, optional_number_flags);
        } else {
            return Some((index, arg));
        }
    }
    None
}

fn positionals_after_values<'a>(args: &[&'a str], value_flags: &[&str], optional_number_flags: &[&str]) -> Vec<&'a str> {
    let mut found = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index];
        if arg.starts_with('-') || arg.starts_with('+') {
            index += consumes_value(arg, args.get(index + 1), value_flags, optional_number_flags);
        } else {
            if !ENV_ASSIGNMENT_RE.is_match(arg) {
                found.push(arg);
            }
            index += 1;
        }
    }
    found
}

fn first_non_flag<'a>(args: &[&'a str]) -> Option<(usize, &'a str)> {
    first_positional(args, &[], &[])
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
            .then(|| ProgramMatch::plain(module, skip + at + 1));
    }
    let name = basename(&words[0]).to_string();
    let name = name.strip_suffix(".exe").unwrap_or(&name).to_string();
    let rest: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    let program_with_sub = |sub: &str, at: usize| ProgramMatch {
        program: format!("{name} {sub}"),
        consumed: skip + 1 + at + 1,
        leading: rest[..at].iter().filter(|word| !word.starts_with('+')).map(|word| word.to_string()).collect(),
    };
    match name.as_str() {
        "cargo" => {
            let (at, sub) = first_positional(&rest, &CARGO_VALUE_FLAGS, &[])?;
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
        "pytest" | "py.test" => Some(ProgramMatch::plain("pytest", skip + 1)),
        "tsc" | "mypy" | "eslint" | "jest" | "vitest" | "mocha" | "rspec" | "phpunit" | "pylint" | "flake8" | "pyright" | "tox"
        | "nox" | "ctest" | "shellcheck" | "cypress" => Some(ProgramMatch::plain(name.clone(), skip + 1)),
        "ruff" => match first_non_flag(&rest) {
            Some((at, "check")) => Some(program_with_sub("check", at)),
            Some((_, "format" | "rule" | "config" | "linter" | "clean" | "server" | "version" | "help" | "analyze")) => None,
            _ => Some(ProgramMatch::plain("ruff check", skip + 1)),
        },
        "playwright" => {
            let (at, sub) = first_non_flag(&rest)?;
            (sub == "test").then(|| program_with_sub(sub, at))
        }
        "mvn" | "mvnw" | "gradle" | "gradlew" | "make" | "gmake" | "just" | "ninja" => {
            let (accepted, value_flags, number_flags): (&[&str], &[&str], &[&str]) = match name.as_str() {
                "mvn" | "mvnw" => (&["test", "verify", "package", "compile"], &MAVEN_VALUE_FLAGS, &[]),
                "gradle" | "gradlew" => (&["test", "check", "build"], &GRADLE_VALUE_FLAGS, &[]),
                "make" | "gmake" => (&["test", "tests", "check", "lint", "ci", "verify"], &MAKE_VALUE_FLAGS, &MAKE_OPTIONAL_NUMBER_FLAGS),
                _ => (&["test", "tests", "check", "lint", "ci", "verify"], &[], &[]),
            };
            positionals_after_values(&rest, value_flags, number_flags)
                .iter()
                .any(|arg| accepted.contains(arg))
                .then(|| ProgramMatch::plain(name.clone(), skip + 1))
        }
        other if NPM_LIKE.contains(&other) => {
            let (at, sub) = first_positional(&rest, &JAVASCRIPT_VALUE_FLAGS, &[])?;
            let leading: Vec<String> = rest[..at].iter().map(|word| word.to_string()).collect();
            let with_leading = |program: String, consumed: usize| ProgramMatch { program, consumed, leading: leading.clone() };
            if matches!(sub, "test" | "t") {
                return Some(with_leading(format!("{other} test"), skip + 1 + at + 1));
            }
            if sub == "run" || sub == "run-script" {
                let script = rest.get(at + 1)?;
                return is_check_script(script).then(|| with_leading(format!("{other} {script}"), skip + 1 + at + 2));
            }
            (is_check_script(sub) && other == "yarn").then(|| with_leading(format!("{other} {sub}"), skip + 1 + at + 1))
        }
        _ => None,
    }
}

static TEST_NARROWING_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\bnot\b"));

fn never_runs_tests(program: &str, arguments: &[String]) -> bool {
    const NON_EXECUTING_FLAGS: [&str; 12] =
        ["--no-run", "--list", "--version", "-V", "--help", "-h", "--collect-only", "--co", "--dry-run", "--fixtures", "--fixtures-per-test", "--listTests"];
    const GO_NON_EXECUTING_FLAGS: [&str; 2] = ["-list", "-c"];
    arguments.iter().any(|argument| {
        let name = argument.split_once('=').map(|(flag, _)| flag).unwrap_or(argument);
        NON_EXECUTING_FLAGS.contains(&name)
            || (program == "cargo nextest" && name == "list")
            || (program == "go test" && GO_NON_EXECUTING_FLAGS.contains(&name))
    })
}

fn narrows_tests(arguments: &[String]) -> bool {
    const VALUE_FLAGS: [&str; 13] = [
        "--skip",
        "--exclude",
        "--exclude-pattern",
        "--deselect",
        "--ignore",
        "--ignore-glob",
        "--ignored",
        "--lf",
        "--last-failed",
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

struct PlainCheck {
    normalized: String,
    working_dir: String,
    env: Vec<(String, String)>,
    tool: Tool,
    arguments: Vec<String>,
    filtered: bool,
    selecting_environment: bool,
}

impl PlainCheck {
    fn proves_success(&self, output: &ParsedOutput) -> bool {
        match self.tool {
            Tool::CargoTest => cargo_test_summary_is_complete(output.body),
            Tool::CargoBuild => cargo_build_summary_is_complete(output.body, denies_warnings(&self.arguments)),
            Tool::Pytest => pytest_summary_is_complete(output.body),
            Tool::GoTest => go_test_summary_is_complete(output.body),
            Tool::ExitCodeOnly => output.exit_code == Some(0),
        }
    }
}

enum Shape {
    NotACheck,
    Plain(Box<PlainCheck>),
    Compound { has_fallback_connector: bool },
}

enum PlainParse {
    Check(Box<PlainCheck>),
    NeverRunsTests,
    NotPlain,
}

fn parse_plain(command: &str, root: &str) -> PlainParse {
    let Some(pieces) = tokenize_plain(command) else { return PlainParse::NotPlain };
    let mut segments: Vec<Vec<String>> = vec![Vec::new()];
    for piece in pieces {
        match piece {
            Piece::Word(word) => segments.last_mut().expect("segment").push(word),
            Piece::And => segments.push(Vec::new()),
        }
    }
    let (working_dir, words) = match segments.as_slice() {
        [words] => (".".to_string(), words),
        [change, words] if change.len() == 2 && change[0] == "cd" && !change[1].starts_with('-') => (change_directory(&change[1], root), words),
        _ => return PlainParse::NotPlain,
    };
    let Some(words) = without_trailing_redirections(words) else { return PlainParse::NotPlain };
    let mut env: Vec<(String, String)> = Vec::new();
    let mut at = 0;
    while let Some(caps) = words.get(at).and_then(|word| ENV_ASSIGNMENT_RE.captures(word)) {
        env.push((caps[1].to_string(), caps[2].to_string()));
        at += 1;
    }
    at += priority_prefix_len(&words[at..]);
    let program_words = &words[at..];
    if program_words.is_empty() {
        return PlainParse::NotPlain;
    }
    let Some(matched) = match_program(program_words) else { return PlainParse::NotPlain };
    let skip = skip_runner_prefix(program_words);
    let program_end = matched.consumed.min(program_words.len()).max(skip);
    let arguments: Vec<String> = program_words[program_end..].iter().map(|word| normalize_argument(word, root)).collect();
    if never_runs_tests(&matched.program, &arguments) || never_runs_tests(&matched.program, &matched.leading) {
        return PlainParse::NeverRunsTests;
    }
    let mut normalized_words: Vec<String> = vec![matched.program.clone()];
    if let Some(toolchain) = program_words[skip..program_end].iter().find(|word| word.starts_with('+')) {
        normalized_words.insert(1, toolchain.clone());
    }
    normalized_words.extend(matched.leading.iter().map(|word| render_word(&normalize_argument(word, root))));
    normalized_words.extend(arguments.iter().map(|argument| render_word(argument)));
    let mut remembered_env: Vec<(String, String)> = env.into_iter().filter(|(name, _)| !HARMLESS_ENV.contains(&name.as_str())).collect();
    remembered_env.sort();
    let selecting_environment = remembered_env.iter().any(|(name, _)| SELECTING_ENV_RE.is_match(name));
    PlainParse::Check(Box::new(PlainCheck {
        normalized: normalized_words.join(" "),
        working_dir,
        env: remembered_env,
        tool: Tool::of(&matched.program),
        filtered: narrows_tests(&arguments),
        arguments,
        selecting_environment,
    }))
}

static SEGMENT_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r#"(?:(?:^|[\s;&|(/])(?:bash|zsh|sh|dash)\s+(?:(?:--?[A-Za-z][\w-]*|[+-]o\s+\w+)\s+)*-[A-Za-z]*c\s+['"])"#,
        r#"|\$\(|[;&|(){}`\n]"#
    ))
});

fn mentions_check(command: &str) -> bool {
    const WRAPPERS: [&str; 16] =
        ["nice", "ionice", "time", "sudo", "command", "exec", "nohup", "env", "timeout", "then", "do", "else", "elif", "if", "while", "until"];
    SEGMENT_SPLIT_RE.split(command).any(|segment| {
        let mut words: Vec<String> = segment.split_whitespace().map(|word| word.trim_matches(['"', '\'']).to_string()).collect();
        let mut after_wrapper = false;
        while let Some(first) = words.first() {
            let is_wrapper = WRAPPERS.contains(&first.as_str());
            let is_option_of_wrapper = after_wrapper && (first.starts_with('-') || first.chars().all(|c| c.is_ascii_digit() || c == '.'));
            if ENV_ASSIGNMENT_RE.is_match(first) || is_wrapper || is_option_of_wrapper || first == "!" {
                after_wrapper |= is_wrapper;
                words.remove(0);
            } else {
                break;
            }
        }
        if words.is_empty() {
            return false;
        }
        match match_program(&words) {
            Some(matched) => {
                let skip = skip_runner_prefix(&words);
                let program_end = matched.consumed.min(words.len()).max(skip);
                !never_runs_tests(&matched.program, &words[program_end..]) && !never_runs_tests(&matched.program, &matched.leading)
            }
            None => false,
        }
    })
}

fn command_shape(command: &str, root: &str) -> Shape {
    match parse_plain(command, root) {
        PlainParse::Check(check) => Shape::Plain(check),
        PlainParse::NeverRunsTests => Shape::NotACheck,
        PlainParse::NotPlain if mentions_check(command) => Shape::Compound { has_fallback_connector: command.contains("||") },
        PlainParse::NotPlain => Shape::NotACheck,
    }
}
