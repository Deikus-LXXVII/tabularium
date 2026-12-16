use crate::command_facts::{CommandFacts, OutputSignals, PayloadExit};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

fn rx(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("invalid check evidence pattern: {err}"))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CheckScope {
    pub working_dirs: Vec<String>,
}

impl CheckScope {
    pub fn describe(&self) -> String {
        if self.working_dirs.is_empty() {
            "compound:".to_string()
        } else {
            format!("plain:dir={}", self.working_dirs.join(","))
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
    Truncated,
    MissingSummary,
    ConflictingExit,
}

impl Unproven {
    pub fn describe(&self) -> String {
        match self {
            Unproven::StatusNotCompleted(status) => format!("status is '{status}', not 'completed'"),
            Unproven::UnsupportedShape => "the command line is more than one plain check command".to_string(),
            Unproven::Truncated => "the command or its output is cut short".to_string(),
            Unproven::MissingSummary => "the output has no complete success summary or exit code".to_string(),
            Unproven::ConflictingExit => "the exit codes the harness recorded disagree or cannot be read".to_string(),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExitReading {
    Unknown,
    Zero,
    NonZero,
    Conflict,
}

fn reconcile_exit(header: Option<u64>, payload: Option<PayloadExit>) -> ExitReading {
    let from_code = |is_zero: bool| if is_zero { ExitReading::Zero } else { ExitReading::NonZero };
    match (payload, header) {
        (Some(PayloadExit::Conflicting), Some(header_code)) if header_code != 0 => ExitReading::NonZero,
        (Some(PayloadExit::Conflicting), _) => ExitReading::Conflict,
        (Some(PayloadExit::Code(code)), Some(header_code)) => {
            if code >= 0 && code as u64 == header_code {
                from_code(code == 0)
            } else if code != 0 && header_code != 0 {
                ExitReading::NonZero
            } else {
                ExitReading::Conflict
            }
        }
        (Some(PayloadExit::Code(code)), None) => from_code(code == 0),
        (None, Some(header_code)) => from_code(header_code == 0),
        (None, None) => ExitReading::Unknown,
    }
}

pub fn evaluate(run: &CommandRun) -> CheckRun {
    evaluate_with(run, &CommandFacts::NONE)
}

pub fn evaluate_with(run: &CommandRun, facts: &CommandFacts) -> CheckRun {
    let plain = match command_shape(run.command, run.workspace_root) {
        Shape::NotACheck => return CheckRun::NotACheck,
        Shape::Plain(check) => Some(check),
        Shape::Compound => None,
    };
    if !matches!(run.status, "completed" | "failed") {
        return CheckRun::Unproven(Unproven::StatusNotCompleted(run.status.to_string()));
    }
    if TRUNCATION_RE.is_match(run.command) {
        return CheckRun::Unproven(Unproven::Truncated);
    }
    let Some(check) = plain else {
        return CheckRun::Unproven(Unproven::UnsupportedShape);
    };
    let preview = normalized_output(run.output);
    let (text, cut_tail) = match &facts.tail {
        Some(tail) if tail.whole => (normalized_output(&tail.text), None),
        Some(tail) => (without_own_preview_cut(&preview).to_string(), Some((normalized_output(&tail.text), tail.signals))),
        None => (preview, None),
    };
    let output = ParsedOutput::read(&text);
    let tail_output = cut_tail.as_ref().map(|(body, _)| ParsedOutput { exit_code: None, body });
    let signals = cut_tail.as_ref().and_then(|(_, signals)| *signals);
    let tool = Some(check.tool);
    let unseen_middle_fails = signals.is_some_and(|scanned| signals_show_failure(scanned, check.tool));
    if output.shows_failure(tool) || tail_output.as_ref().is_some_and(|tail| tail.shows_failure(tool)) || unseen_middle_fails {
        return CheckRun::Failed;
    }
    let exit = reconcile_exit(output.exit_code, facts.exit);
    if run.status == "failed" || exit == ExitReading::NonZero {
        return CheckRun::Failed;
    }
    if exit == ExitReading::Conflict {
        return CheckRun::Unproven(Unproven::ConflictingExit);
    }
    if text.trim().is_empty() && exit != ExitReading::Zero {
        return CheckRun::Unproven(Unproven::MissingSummary);
    }
    match &tail_output {
        None if TRUNCATION_RE.is_match(&text) => return CheckRun::Unproven(Unproven::Truncated),
        Some(tail) => {
            let middle_is_cut_or_unscanned = signals.is_none_or(|scanned| scanned.contains(OutputSignals::TRUNCATION));
            let cut_anywhere = TRUNCATION_RE.is_match(&text) || TRUNCATION_RE.is_match(tail.body) || middle_is_cut_or_unscanned;
            if facts.exit != Some(PayloadExit::Code(0)) || cut_anywhere {
                return CheckRun::Unproven(Unproven::Truncated);
            }
        }
        _ => {}
    }
    let unread = |parsed: &ParsedOutput| has_unstripped_control(parsed.body) || parsed.names_an_unread_exit_status();
    if has_unstripped_control(&text) || output.names_an_unread_exit_status() || tail_output.as_ref().is_some_and(unread) {
        return CheckRun::Unproven(Unproven::MissingSummary);
    }
    let proven = match &tail_output {
        Some(tail) => check.proves_success_on_tail(&output, tail, signals.unwrap_or_default()),
        None => check.proves_success(&output, exit == ExitReading::Zero),
    };
    if !proven {
        return CheckRun::Unproven(Unproven::MissingSummary);
    }
    CheckRun::Passed { normalized: check.normalized, scope: CheckScope { working_dirs: vec![check.working_dir] } }
}

pub fn is_plain_check(command: &str, workspace_root: &str) -> bool {
    matches!(parse_plain(command, workspace_root), PlainParse::Check(_))
}

const INPUT_MARKER: &str = "\nInput: ";
const OUTPUT_MARKER: &str = "\nOutput: ";

pub fn is_one_plain_check_chunk(chunk_text: &str, command: &str, workspace_root: &str) -> bool {
    if !is_plain_check(command, workspace_root) {
        return false;
    }
    let Some(input_at) = chunk_text.find(INPUT_MARKER) else { return false };
    let (head, rest) = chunk_text.split_at(input_at + INPUT_MARKER.len());
    if head.contains(OUTPUT_MARKER) {
        return false;
    }
    match rest.split(OUTPUT_MARKER).collect::<Vec<_>>().as_slice() {
        [input] => !input.contains('\n'),
        [_, output] => !output.trim().is_empty(),
        _ => false,
    }
}

const FORBIDDEN_FOLLOW_UP_CHARACTERS: [char; 14] = [';', '|', '&', '<', '>', '$', '`', '(', ')', '{', '}', '\\', '\n', '\r'];
const INERT_GIT_SUBCOMMANDS: [&str; 8] = ["status", "diff", "log", "show", "add", "commit", "rev-parse", "branch"];
const INERT_PROGRAMS: [&str; 7] = ["ls", "pwd", "cat", "head", "tail", "wc", "echo"];
const SEARCH_PROGRAMS: [&str; 2] = ["grep", "rg"];

fn names_an_option_that_runs_or_writes(program: &str, arguments: &[&str]) -> bool {
    let banned_prefixes: &[&str] = match program {
        "rg" => &["--pre", "--hostname-bin"],
        "git" => &["--output", "--exec-path", "--git-dir", "--work-tree", "--ext-diff", "--edit", "-e"],
        _ => &[],
    };
    arguments.iter().any(|argument| banned_prefixes.iter().any(|prefix| argument.starts_with(prefix)))
}

fn follow_up_output_shows_failure(output: &str) -> bool {
    match ParsedOutput::read(output).exit_code {
        Some(code) => code != 0,
        None => HARD_FAILURE_RE.is_match(output),
    }
}

pub fn is_inert_follow_up(chunk_text: &str, command: &str, status: &str) -> bool {
    is_inert_follow_up_with(chunk_text, command, status, &CommandFacts::NONE)
}

pub fn is_inert_follow_up_with(chunk_text: &str, command: &str, status: &str, facts: &CommandFacts) -> bool {
    match facts.exit {
        Some(PayloadExit::Code(code)) if code != 0 => return false,
        Some(PayloadExit::Conflicting) => return false,
        _ => {}
    }
    if facts.tail.as_ref().is_some_and(|tail| follow_up_output_shows_failure(&normalized_output(&tail.text))) {
        return false;
    }
    if status != "completed" || chunk_text.matches(OUTPUT_MARKER).count() > 1 {
        return false;
    }
    if command.contains(FORBIDDEN_FOLLOW_UP_CHARACTERS) || TRUNCATION_RE.is_match(command) {
        return false;
    }
    let hides_a_word_boundary = command.chars().any(|character| character.is_whitespace() && character != ' ');
    if hides_a_word_boundary || !command.starts_with(|character: char| character.is_ascii_alphabetic()) {
        return false;
    }
    if chunk_text.split_once(OUTPUT_MARKER).is_some_and(|(_, output)| follow_up_output_shows_failure(&normalized_output(output))) {
        return false;
    }
    let unquoted: String = command.chars().filter(|character| *character != '\'' && *character != '"').collect();
    let words: Vec<&str> = unquoted.split_whitespace().collect();
    let Some((&program, arguments)) = words.split_first() else { return false };
    let allowed = match program {
        "git" => arguments.first().is_some_and(|subcommand| INERT_GIT_SUBCOMMANDS.contains(subcommand)),
        name => INERT_PROGRAMS.contains(&name) || SEARCH_PROGRAMS.contains(&name),
    };
    allowed && !names_an_option_that_runs_or_writes(program, arguments)
}

pub fn identify(command: &str, workspace_root: &str) -> Option<CheckIdentity> {
    match command_shape(command, workspace_root) {
        Shape::NotACheck => None,
        Shape::Plain(check) => Some(CheckIdentity { normalized: check.normalized, scope: CheckScope { working_dirs: vec![check.working_dir] } }),
        Shape::Compound => {
            Some(CheckIdentity { normalized: command.split_whitespace().collect::<Vec<_>>().join(" "), scope: CheckScope::default() })
        }
    }
}

pub fn parse_command_chunk(chunk_text: &str) -> Option<CommandChunk> {
    parse_command_chunk_in(chunk_text, "")
}

pub fn parse_command_chunk_in(chunk_text: &str, workspace_root: &str) -> Option<CommandChunk> {
    let start = chunk_text.find(INPUT_MARKER)? + INPUT_MARKER.len();
    let rest = &chunk_text[start..];
    if rest.matches(OUTPUT_MARKER).nth(1).is_some() {
        let whole = rest.trim();
        return (!whole.is_empty()).then(|| CommandChunk { command: whole.to_string(), output: String::new() });
    }
    let (input, output) = match rest.find(OUTPUT_MARKER) {
        Some(at) => (&rest[..at], rest[at + OUTPUT_MARKER.len()..].to_string()),
        None => (without_summary_line(rest), String::new()),
    };
    let input = input.trim();
    if input.is_empty() {
        return None;
    }
    Some(CommandChunk { command: command_from_input(input, workspace_root), output })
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

fn is_bare_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || "_./:=@%+,-".contains(character)
}

fn shell_quote(word: &str) -> String {
    if !word.is_empty() && word.chars().all(is_bare_char) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

const DIRECTORY_CONTEXT_KEYS: [&str; 3] = ["workdir", "cwd", "working_dir"];

const INERT_INPUT_KEYS: [&str; 16] = [
    "command",
    "cmd",
    "env",
    "description",
    "timeout",
    "timeout_ms",
    "run_in_background",
    "dangerouslyDisableSandbox",
    "with_escalated_permissions",
    "sandbox_permissions",
    "justification",
    "prefix_rule",
    "yield_time_ms",
    "max_output_tokens",
    "login",
    "tty",
];

fn is_known_input_key(key: &str) -> bool {
    DIRECTORY_CONTEXT_KEYS.contains(&key) || INERT_INPUT_KEYS.contains(&key)
}

fn unresolved_context(detail: &str) -> String {
    format!("unresolved-context {}; ", shell_quote(detail))
}

fn resolved_directory(value: &Value, root: &str) -> Option<String> {
    let Value::String(path) = value else { return None };
    if !path.starts_with('/') {
        return None;
    }
    normalize_path_value(path, false, anchor_directory(root, ".").as_deref())
}

fn execution_context_prefix(fields: &serde_json::Map<String, Value>, root: &str) -> String {
    let mut prefix = String::new();
    let mut directories: Vec<String> = Vec::new();
    for key in DIRECTORY_CONTEXT_KEYS {
        match fields.get(key) {
            None | Some(Value::Null) => {}
            Some(value) => match resolved_directory(value, root) {
                Some(directory) if directories.contains(&directory) => {}
                Some(directory) => directories.push(directory),
                None => prefix.push_str(&unresolved_context(key)),
            },
        }
    }
    match directories.as_slice() {
        [] => {}
        [directory] if directory == "." => {}
        [directory] => prefix.push_str(&format!("cd {directory} && ")),
        _ => prefix.push_str(&unresolved_context("conflicting-directories")),
    }
    for (key, value) in fields.iter().filter(|(key, _)| !is_known_input_key(key)) {
        prefix.push_str(&unresolved_context(&format!("{key} {value}")));
    }
    match fields.get("env") {
        None | Some(Value::Null) => {}
        Some(Value::Object(variables)) if variables.is_empty() => {}
        Some(value) => prefix.push_str(&unresolved_context(&format!("env {value}"))),
    }
    prefix
}

fn command_text(value: &Value) -> Option<String> {
    match value {
        Value::String(command) => Some(command.clone()),
        Value::Array(parts) => {
            let words: Option<Vec<&str>> = parts.iter().map(Value::as_str).collect();
            words.map(|words| words.into_iter().map(shell_quote).collect::<Vec<_>>().join(" "))
        }
        _ => None,
    }
}

fn read_command(input: &str, root: &str) -> String {
    if !input.starts_with('{') {
        return input.to_string();
    }
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(input) else { return input.to_string() };
    let mut found: Option<String> = None;
    for key in ["command", "cmd"] {
        let Some(value) = fields.get(key) else { continue };
        let Some(command) = command_text(value) else { return input.to_string() };
        if found.replace(command).is_some() {
            return input.to_string();
        }
    }
    match found {
        Some(command) => format!("{}{command}", execution_context_prefix(&fields, root)),
        None => input.to_string(),
    }
}

fn command_from_input(input: &str, root: &str) -> String {
    let command = read_command(input, root);
    match TRUNCATION_RE.find(input) {
        Some(marker) if !TRUNCATION_RE.is_match(&command) => format!("{command} {}", marker.as_str()),
        _ => command,
    }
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

static ANSI_SEQUENCE_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"\x1b(?:\[[0-?]*[ -/]*[@-~]|",
        r"[\]PX^_][^\x07\x1b\u{9c}\r\n]*(?:\x07|\x1b\\|\u{9c})|",
        r"[@-OQ-WYZ\\])"
    ))
});

static EXIT_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"^(?:Duration: [hms. ]*[0-9][0-9hms. ]*\n)?Command exited with code (0|[1-9][0-9]*)\.\n\n",
        r"(?:Command output:(?:\n|$)|No output from the command\.\s*$)"
    ))
});

static EXIT_STATUS_MENTION_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)\bexit(?:ed)?(?:\s+with)?\s+(?:code|status)\b"));

static ZERO_FILES_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)(?:\bno python files found\b|\b0 files? (?:left unchanged|already formatted|would be left unchanged)\b|",
        r"\bin 0 source files\b|\bthere are no \.py\[i\] files\b)"
    ))
});

static OWN_PREVIEW_CUT_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"\.\.\. \[\+[0-9]+ chars\]\s*$"));

fn without_own_preview_cut(preview: &str) -> &str {
    OWN_PREVIEW_CUT_RE.find(preview).map_or(preview, |marker| &preview[..marker.start()])
}

fn signals_show_failure(signals: OutputSignals, tool: Tool) -> bool {
    signals.contains(OutputSignals::HARD_FAILURE)
        || signals.contains(OutputSignals::FAILURE_MARKER)
        || (tool == Tool::Pytest && signals.contains(OutputSignals::PYTEST_ERROR))
}

pub fn scan_output_signals(output: &str) -> OutputSignals {
    let normalized = normalized_output(output);
    let body = ParsedOutput::read(&normalized).body;
    let findings = [
        (TRUNCATION_RE.is_match(&normalized), OutputSignals::TRUNCATION),
        (CARGO_WARNING_RE.is_match(body), OutputSignals::WARNING),
        (HARD_FAILURE_RE.is_match(body), OutputSignals::HARD_FAILURE),
        (FAILURE_MARKER_RE.is_match(body), OutputSignals::FAILURE_MARKER),
        (PYTEST_ERROR_RE.is_match(body), OutputSignals::PYTEST_ERROR),
        (ZERO_FILES_RE.is_match(body), OutputSignals::ZERO_FILES),
    ];
    findings.into_iter().filter(|(found, _)| *found).fold(OutputSignals::default(), |signals, (_, signal)| signals.with(signal))
}

fn normalized_output(output: &str) -> String {
    let text = ANSI_SEQUENCE_RE.replace_all(output, "").replace("\r\n", "\n").replace('\r', "\n");
    text.trim_start_matches('\u{feff}').to_string()
}

fn has_unstripped_control(text: &str) -> bool {
    text.chars().any(|character| character == '\x1b' || ('\u{80}'..='\u{9f}').contains(&character))
}

struct ParsedOutput<'a> {
    exit_code: Option<u64>,
    body: &'a str,
}

impl<'a> ParsedOutput<'a> {
    fn read(output: &'a str) -> Self {
        match EXIT_HEADER_RE.captures(output) {
            Some(caps) => {
                let header = caps.get(0).map_or(0, |found| found.end());
                ParsedOutput { exit_code: Some(caps[1].parse().unwrap_or(u64::MAX)), body: &output[header..] }
            }
            None => ParsedOutput { exit_code: None, body: output },
        }
    }

    fn names_an_unread_exit_status(&self) -> bool {
        self.exit_code.is_none() && EXIT_STATUS_MENTION_RE.is_match(self.body)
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

static RUNNING_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^running ([0-9]+) tests?$"));
static TEST_RESULT_OK_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"^test result: ok\. ([0-9]+) passed; 0 failed",
        r"(?:; ([0-9]+) ignored(?:; ([0-9]+) measured(?:; 0 filtered out(?:; finished in [0-9.]+s)?)?)?)?$"
    ))
});
static PYTEST_SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"^(?:=+ )?([0-9]+) passed(?:, [0-9]+ (?:skipped|warnings?))* in [0-9.]+s(?: \([0-9:]+\))?(?: =+)?$")
});
static GO_OK_PACKAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"^ok\s+\S+\s+(?:([0-9]+(?:\.[0-9]+)?s)|\(cached\))(?:\s+coverage: .*?)?(?:\s+\[no tests to run\])?$")
});
static GO_NO_TEST_FILES_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^\?\s+\S+\s+\[no test files\]$"));
static GO_VERBOSE_LINE_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^(?:\s*=== RUN\s+\S+|\s*--- PASS: \S+ \([0-9.]+s\)|PASS)$"));
static CARGO_FINISHED_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^Finished\b"));
static CARGO_WARNING_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?m)^\s*warning:"));

fn cargo_test_summary_is_complete(body: &str, starts_mid_output: bool) -> bool {
    let mut announced: Option<u64> = None;
    let mut headers = 0;
    let mut passed_total = 0u64;
    let mut ended_on_result = false;
    let mut orphan_result_seen = false;
    for line in body.lines().map(str::trim_end).filter(|line| !line.is_empty()) {
        ended_on_result = false;
        if let Some(caps) = RUNNING_HEADER_RE.captures(line) {
            let Ok(count) = caps[1].parse::<u64>() else { return false };
            if announced.replace(count).is_some() {
                return false;
            }
            headers += 1;
        } else if line.starts_with("test result: ") {
            let expected = match announced.take() {
                Some(count) => Some(count),
                None if starts_mid_output && headers == 0 && !orphan_result_seen => {
                    orphan_result_seen = true;
                    None
                }
                None => return false,
            };
            let Some(caps) = TEST_RESULT_OK_RE.captures(line) else { return false };
            let mut counts = [0u64; 3];
            for (slot, group) in counts.iter_mut().zip(1..=3) {
                if let Some(found) = caps.get(group) {
                    let Ok(value) = found.as_str().parse() else { return false };
                    *slot = value;
                }
            }
            let Some(accounted_for) = counts.iter().try_fold(0u64, |sum, count| sum.checked_add(*count)) else { return false };
            if expected.is_some_and(|count| accounted_for != count) {
                return false;
            }
            let Some(sum) = passed_total.checked_add(counts[0]) else { return false };
            passed_total = sum;
            ended_on_result = true;
        }
    }
    announced.is_none() && (headers > 0 || starts_mid_output) && passed_total > 0 && ended_on_result
}

fn cargo_build_summary_is_complete(body: &str, denies_warnings: bool) -> bool {
    CARGO_FINISHED_RE.is_match(last_line(body)) && !(denies_warnings && CARGO_WARNING_RE.is_match(body))
}

fn pytest_summary_is_complete(body: &str) -> bool {
    PYTEST_SUMMARY_RE.captures(last_line(body)).and_then(|caps| caps[1].parse::<u64>().ok()).is_some_and(|passed| passed > 0)
}

fn go_test_summary_is_complete(body: &str, verbose: bool) -> bool {
    let mut ran_a_package = false;
    let mut ended_on_package = false;
    for line in body.lines().map(str::trim_end).filter(|line| !line.is_empty()) {
        ended_on_package = true;
        if let Some(caps) = GO_OK_PACKAGE_RE.captures(line) {
            ran_a_package |= caps.get(1).is_some() && !line.contains("[no tests to run]");
        } else if !GO_NO_TEST_FILES_RE.is_match(line) {
            if !(verbose && GO_VERBOSE_LINE_RE.is_match(line)) {
                return false;
            }
            ended_on_package = false;
        }
    }
    ran_a_package && ended_on_package
}

const SHELL_SYNTAX: [char; 21] =
    ['>', '<', '|', ';', '&', '$', '`', '(', ')', '{', '}', '\\', '*', '?', '~', '!', '#', '\'', '"', '\n', '\r'];

const ALLOWED_ENVIRONMENT: [&str; 8] = [
    "RUST_BACKTRACE",
    "RUST_LOG",
    "CARGO_TERM_COLOR",
    "NO_COLOR",
    "PYTHONDONTWRITEBYTECODE",
    "CARGO_TARGET_DIR",
    "CARGO_INCREMENTAL",
    "CARGO_BUILD_JOBS",
];

fn is_blank(character: char) -> bool {
    character == ' ' || character == '\t'
}

fn is_integer(word: &str) -> bool {
    let digits = word.strip_prefix('-').unwrap_or(word);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

fn is_relative_directory(word: &str) -> bool {
    !word.is_empty() && !word.starts_with(['-', '/']) && word.chars().all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
}

fn is_name(word: &str) -> bool {
    !word.is_empty() && !word.starts_with('-') && word.chars().all(|c| c.is_ascii_alphanumeric() || "._,:/-".contains(c))
}

fn is_path(word: &str) -> bool {
    !word.is_empty() && !word.starts_with('-') && word.chars().all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
}

fn is_cache_provider_off(word: &str) -> bool {
    word == "no:cacheprovider"
}

fn is_allowed_environment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, value)| {
        ALLOWED_ENVIRONMENT.contains(&name) && value.chars().all(|c| c.is_ascii_alphanumeric() || "._,:=/-".contains(c))
    })
}

type ValuedFlag = (&'static str, fn(&str) -> bool);

struct Grammar {
    switches: &'static [&'static str],
    valued: &'static [ValuedFlag],
    positional: Option<fn(&str) -> bool>,
}

impl Grammar {
    fn valued_width(&self, arguments: &[&str], at: usize) -> Option<usize> {
        let word = arguments[at];
        self.valued.iter().find_map(|(flag, is_value)| {
            let spaced = word == *flag && arguments.get(at + 1).is_some_and(|value| is_value(value));
            let attached = flag.starts_with("--") && word.strip_prefix(flag).and_then(|rest| rest.strip_prefix('=')).is_some_and(is_value);
            if spaced {
                Some(2)
            } else {
                attached.then_some(1)
            }
        })
    }

    fn accepts(&self, arguments: &[&str]) -> bool {
        let mut at = 0;
        while let Some(&word) = arguments.get(at) {
            at += if self.switches.contains(&word) {
                1
            } else if let Some(width) = self.valued_width(arguments, at) {
                width
            } else if self.positional.is_some_and(|is_positional| is_positional(word)) {
                1
            } else {
                return false;
            };
        }
        true
    }
}

const CARGO_GRAMMAR: Grammar = Grammar {
    switches: &[
        "--locked",
        "--offline",
        "--frozen",
        "--workspace",
        "--all-targets",
        "--all-features",
        "--no-default-features",
        "--release",
        "--lib",
        "--bins",
        "--tests",
        "-q",
        "--quiet",
        "-v",
    ],
    valued: &[
        ("--features", is_name),
        ("-F", is_name),
        ("-p", is_name),
        ("--package", is_name),
        ("--test", is_name),
        ("--bin", is_name),
        ("--target-dir", is_name),
        ("--manifest-path", is_name),
        ("-j", is_name),
        ("--jobs", is_name),
    ],
    positional: None,
};

const PYTEST_GRAMMAR: Grammar = Grammar {
    switches: &["-q", "-v", "-x", "-ra", "--tb=short", "--tb=long", "--tb=line", "--tb=no"],
    valued: &[("-p", is_cache_provider_off)],
    positional: Some(is_path),
};

const GO_TEST_GRAMMAR: Grammar = Grammar { switches: &["-race", "-count=1", "-v", "-cover"], valued: &[], positional: Some(is_path) };

const MYPY_GRAMMAR: Grammar = Grammar { switches: &["--strict"], valued: &[("--config-file", is_path)], positional: Some(is_path) };

const PATHS_ONLY_GRAMMAR: Grammar = Grammar { switches: &[], valued: &[], positional: Some(is_path) };

fn is_warning_denial(tail: &[&str]) -> bool {
    match tail {
        ["-D", "warnings"] => true,
        ["-D", "warnings", "-D", lint] => {
            lint.strip_prefix("clippy::").is_some_and(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
        }
        _ => false,
    }
}

fn denies_warnings(arguments: &[String]) -> bool {
    arguments.windows(2).any(|pair| pair[0] == "-D" && pair[1] == "warnings")
}

struct Recognised<'a> {
    program: &'static str,
    tool: Tool,
    arguments: &'a [&'a str],
}

fn recognise<'a>(words: &'a [&'a str]) -> Option<Recognised<'a>> {
    let (&name, rest) = words.split_first()?;
    let found = |program: &'static str, tool: Tool, skipped: usize| Some(Recognised { program, tool, arguments: &words[skipped..] });
    match (name, rest) {
        ("cargo", ["test", ..]) => found("cargo test", Tool::CargoTest, 2),
        ("cargo", ["build", ..]) => found("cargo build", Tool::CargoBuild, 2),
        ("cargo", ["check", ..]) => found("cargo check", Tool::CargoBuild, 2),
        ("cargo", ["clippy", ..]) => found("cargo clippy", Tool::CargoBuild, 2),
        ("cargo", ["fmt", ..]) if rest.contains(&"--check") => found("cargo fmt", Tool::ExitCodeOnly, 2),
        ("go", ["test", ..]) => found("go test", Tool::GoTest, 2),
        ("pytest", _) => found("pytest", Tool::Pytest, 1),
        ("python" | "python3", ["-m", "pytest", ..]) => found("pytest", Tool::Pytest, 3),
        ("tsc", _) => found("tsc", Tool::ExitCodeOnly, 1),
        ("mypy", _) => found("mypy", Tool::ExitCodeOnly, 1),
        ("ruff", ["check", ..]) => found("ruff check", Tool::ExitCodeOnly, 2),
        ("ruff", ["format", ..]) if rest.contains(&"--check") => found("ruff format", Tool::ExitCodeOnly, 2),
        _ => None,
    }
}

fn accepted_arguments(found: &Recognised) -> bool {
    let arguments = found.arguments;
    match found.program {
        "cargo test" | "cargo build" | "cargo check" => CARGO_GRAMMAR.accepts(arguments),
        "cargo clippy" => match arguments.iter().position(|word| *word == "--") {
            Some(at) => CARGO_GRAMMAR.accepts(&arguments[..at]) && is_warning_denial(&arguments[at + 1..]),
            None => CARGO_GRAMMAR.accepts(arguments),
        },
        "cargo fmt" => matches!(arguments, ["--check"] | ["--all", "--check"]),
        "go test" => GO_TEST_GRAMMAR.accepts(arguments),
        "pytest" => PYTEST_GRAMMAR.accepts(arguments),
        "tsc" => matches!(arguments, ["--noEmit"]) || matches!(arguments, ["--noEmit", "-p", path] if is_path(path)),
        "mypy" => MYPY_GRAMMAR.accepts(arguments),
        "ruff check" => PATHS_ONLY_GRAMMAR.accepts(arguments),
        "ruff format" => arguments.split_first().is_some_and(|(first, paths)| *first == "--check" && PATHS_ONLY_GRAMMAR.accepts(paths)),
        _ => false,
    }
}

fn never_runs_tests(program: &str, arguments: &[&str]) -> bool {
    const NON_EXECUTING_FLAGS: [&str; 11] =
        ["--no-run", "--list", "--version", "-V", "--help", "-h", "--collect-only", "--co", "--dry-run", "--fixtures", "--fixtures-per-test"];
    const GO_NON_EXECUTING_FLAGS: [&str; 2] = ["-list", "-c"];
    arguments.iter().any(|argument| {
        let name = argument.split_once('=').map(|(flag, _)| flag).unwrap_or(argument);
        NON_EXECUTING_FLAGS.contains(&name) || (program == "go test" && GO_NON_EXECUTING_FLAGS.contains(&name))
    })
}

fn priority_prefix_len(words: &[&str]) -> usize {
    let mut at = 0;
    let mut niced = false;
    let mut ioniced = false;
    loop {
        match words.get(at).copied() {
            Some("nice") if !niced => {
                niced = true;
                at += if words.get(at + 1) == Some(&"-n") && words.get(at + 2).is_some_and(|level| is_integer(level)) { 3 } else { 1 };
            }
            Some("ionice") if !ioniced && words.get(at + 1) == Some(&"-c") && words.get(at + 2).is_some_and(|class| is_integer(class)) => {
                ioniced = true;
                at += if words.get(at + 3) == Some(&"-n") && words.get(at + 4).is_some_and(|level| is_integer(level)) { 5 } else { 3 };
            }
            _ => return at,
        }
    }
}

fn clean_path(path: &str) -> Option<String> {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => return None,
            other => segments.push(other),
        }
    }
    Some(segments.join("/"))
}

fn anchor_directory(root: &str, working_dir: &str) -> Option<String> {
    if !root.starts_with('/') {
        return None;
    }
    let root = clean_path(root).filter(|cleaned| !cleaned.is_empty())?;
    Some(if working_dir == "." { root } else { format!("{root}/{working_dir}") })
}

fn normalize_path_value(value: &str, go_package: bool, anchor: Option<&str>) -> Option<String> {
    if value.starts_with('/') {
        let cleaned = clean_path(value)?;
        let anchor = anchor?;
        let inside = if cleaned == anchor { "" } else { cleaned.strip_prefix(anchor)?.strip_prefix('/')? };
        return Some(match (inside.is_empty(), go_package) {
            (true, _) => ".".to_string(),
            (false, true) => format!("./{inside}"),
            (false, false) => inside.to_string(),
        });
    }
    clean_path(value)?;
    if go_package {
        return Some(value.to_string());
    }
    let stripped = value.strip_prefix("./").filter(|rest| !rest.is_empty()).unwrap_or(value);
    (!stripped.starts_with('/')).then(|| stripped.to_string())
}

fn normalize_argument(word: &str, go_package: bool, anchor: Option<&str>) -> Option<String> {
    if word.starts_with('-') {
        return match word.split_once('=') {
            Some((flag, value)) => Some(format!("{flag}={}", normalize_path_value(value, go_package, anchor)?)),
            None => Some(word.to_string()),
        };
    }
    normalize_path_value(word, go_package, anchor)
}

fn normalize_arguments(words: &[&str], go_package: bool, anchor: Option<&str>) -> Option<Vec<String>> {
    let mut arguments = Vec::with_capacity(words.len());
    let mut previous: Option<&str> = None;
    for word in words {
        let output_location = previous == Some("--target-dir") || word.starts_with("--target-dir=");
        arguments.push(if output_location { word.to_string() } else { normalize_argument(word, go_package, anchor)? });
        previous = Some(word);
    }
    Some(arguments)
}

struct PlainCheck {
    normalized: String,
    working_dir: String,
    tool: Tool,
    arguments: Vec<String>,
}

impl PlainCheck {
    fn proves_success_on_tail(&self, preview: &ParsedOutput, tail: &ParsedOutput, signals: OutputSignals) -> bool {
        match self.tool {
            Tool::CargoTest => cargo_test_summary_is_complete(tail.body, true),
            Tool::CargoBuild => {
                let warned = CARGO_WARNING_RE.is_match(preview.body) || CARGO_WARNING_RE.is_match(tail.body) || signals.contains(OutputSignals::WARNING);
                CARGO_FINISHED_RE.is_match(last_line(tail.body)) && !(denies_warnings(&self.arguments) && warned)
            }
            Tool::Pytest => pytest_summary_is_complete(tail.body),
            Tool::GoTest => go_test_summary_is_complete(tail.body, self.arguments.iter().any(|argument| argument == "-v")),
            Tool::ExitCodeOnly => {
                !ZERO_FILES_RE.is_match(preview.body) && !ZERO_FILES_RE.is_match(tail.body) && !signals.contains(OutputSignals::ZERO_FILES)
            }
        }
    }

    fn proves_success(&self, output: &ParsedOutput, exit_is_zero: bool) -> bool {
        match self.tool {
            Tool::CargoTest => cargo_test_summary_is_complete(output.body, false),
            Tool::CargoBuild => cargo_build_summary_is_complete(output.body, denies_warnings(&self.arguments)),
            Tool::Pytest => pytest_summary_is_complete(output.body),
            Tool::GoTest => go_test_summary_is_complete(output.body, self.arguments.iter().any(|argument| argument == "-v")),
            Tool::ExitCodeOnly => exit_is_zero && !ZERO_FILES_RE.is_match(output.body),
        }
    }
}

enum Shape {
    NotACheck,
    Plain(Box<PlainCheck>),
    Compound,
}

enum PlainParse {
    Check(Box<PlainCheck>),
    NeverRunsTests,
    NotPlain,
}

fn split_plain_line(command: &str) -> Option<(Option<&str>, Vec<&str>)> {
    let (directory, program_text) = match command.split_once("&&") {
        Some((head, tail)) => match head.split(is_blank).filter(|word| !word.is_empty()).collect::<Vec<_>>().as_slice() {
            ["cd", directory] if is_relative_directory(directory) => (Some(*directory), tail),
            _ => return None,
        },
        None => (None, command),
    };
    if program_text.contains(SHELL_SYNTAX) {
        return None;
    }
    Some((directory, program_text.split(is_blank).filter(|word| !word.is_empty()).collect()))
}

fn parse_plain(command: &str, root: &str) -> PlainParse {
    let Some((directory, words)) = split_plain_line(command) else { return PlainParse::NotPlain };
    let mut at = 0;
    while let Some(word) = words.get(at).filter(|word| word.contains('=')) {
        if !is_allowed_environment(word) {
            return PlainParse::NotPlain;
        }
        at += 1;
    }
    at += priority_prefix_len(&words[at..]);
    let Some(found) = recognise(&words[at..]) else { return PlainParse::NotPlain };
    if never_runs_tests(found.program, found.arguments) {
        return PlainParse::NeverRunsTests;
    }
    if !accepted_arguments(&found) {
        return PlainParse::NotPlain;
    }
    let working_dir = match directory.map(clean_path) {
        None => ".".to_string(),
        Some(Some(cleaned)) if cleaned.is_empty() => ".".to_string(),
        Some(Some(cleaned)) => cleaned,
        Some(None) => return PlainParse::NotPlain,
    };
    let anchor = anchor_directory(root, &working_dir);
    let Some(arguments) = normalize_arguments(found.arguments, found.tool == Tool::GoTest, anchor.as_deref()) else {
        return PlainParse::NotPlain;
    };
    let normalized = std::iter::once(found.program.to_string()).chain(arguments.iter().cloned()).collect::<Vec<_>>().join(" ");
    PlainParse::Check(Box::new(PlainCheck {
        normalized,
        working_dir,
        tool: found.tool,
        arguments,
    }))
}

static CHECK_MENTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?:^|[^A-Za-z0-9_])(?:cargo(?:\s+\+\S+)?\s+(?:test|build|check|clippy|fmt)|go\s+test|pytest|tsc|mypy|ruff\s+(?:check|format))",
        r"(?:[^A-Za-z0-9_]|$)"
    ))
});

static QUOTED_TEXT_RE: LazyLock<Regex> = LazyLock::new(|| rx(r#"'[^']*'|"(?:[^"\\]|\\.)*""#));

static CD_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^[ \t]*cd[ \t]+([A-Za-z0-9._/-]+)[ \t]*&&[ \t]*"));

pub struct SimpleWord<'a> {
    pub text: &'a str,
    pub literal: bool,
}

pub fn simple_command(command: &str) -> Option<Vec<SimpleWord<'_>>> {
    let rest = match CD_PREFIX_RE.captures(command) {
        Some(prefix) if is_relative_directory(&prefix[1]) && clean_path(&prefix[1]).is_some() => &command[prefix.get(0)?.end()..],
        _ => command,
    };
    let mut words = Vec::new();
    let mut at = 0;
    while at < rest.len() {
        let tail = &rest[at..];
        let trimmed = tail.trim_start_matches(is_blank);
        at += tail.len() - trimmed.len();
        if trimmed.is_empty() {
            break;
        }
        let (word, literal, width) = match trimmed.strip_prefix('\'') {
            Some(inside) => {
                let closing = inside.find('\'')?;
                (&inside[..closing], true, closing + 2)
            }
            None => {
                let width = trimmed.find(is_blank).unwrap_or(trimmed.len());
                (&trimmed[..width], false, width)
            }
        };
        if !literal && !word.chars().all(is_bare_char) {
            return None;
        }
        if trimmed[width..].chars().next().is_some_and(|next| !is_blank(next)) {
            return None;
        }
        words.push(SimpleWord { text: word, literal });
        at += width;
    }
    (!words.is_empty()).then_some(words)
}

fn command_shape(command: &str, root: &str) -> Shape {
    match parse_plain(command, root) {
        PlainParse::Check(check) => Shape::Plain(check),
        PlainParse::NeverRunsTests => Shape::NotACheck,
        PlainParse::NotPlain if CHECK_MENTION_RE.is_match(&QUOTED_TEXT_RE.replace_all(command, " ")) => Shape::Compound,
        PlainParse::NotPlain => Shape::NotACheck,
    }
}
