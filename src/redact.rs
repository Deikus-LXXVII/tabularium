use crate::fnmatch::fnmatch;
use crate::pyjson;
use crate::text::py_strip;
use memchr::memmem;
use regex::bytes::{Captures, Regex};
use regex::Regex as StrRegex;
use serde_json::Value;
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

fn rx(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("invalid redaction pattern {pattern}: {err}"))
}

static PRIVATE_KEY_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| rx(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)"));

static TOKEN_HINT: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?:sk-ant-|sk-|sk_live_|sk_test_|rk_live_|rk_test_|pk_live_|whsec_|xai-|",
        r"ghp_|gho_|ghu_|ghs_|ghr_|github_pat_|xox[baprs]-|hooks\.slack\.com/services/|",
        r"AKIA|ASIA|AIza|glpat-|hf_|gsk_|npm_|pypi-|SG\.|eyJ|ya29\.|-----BEGIN)"
    ))
});

pub struct TokenRule {
    pub name: &'static str,
    pub pattern: Regex,
    pub replacement: &'static str,
}

static TOKEN_PATTERNS: LazyLock<Vec<TokenRule>> = LazyLock::new(|| {
    let table: [(&str, &str, &str); 21] = [
        ("anthropic_key", r"\bsk-ant-[A-Za-z0-9_-]{16,}\b", "[REDACTED:ANTHROPIC_KEY]"),
        ("api_key", r"\bsk-(?:proj-|svcacct-|admin-|live-|test-)?[A-Za-z0-9_-]{20,}\b", "[REDACTED:API_KEY]"),
        ("stripe_key", r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}\b", "[REDACTED:STRIPE_KEY]"),
        ("stripe_webhook", r"\bwhsec_[A-Za-z0-9]{16,}\b", "[REDACTED:STRIPE_WEBHOOK]"),
        ("xai_key", r"\bxai-[A-Za-z0-9_-]{20,}\b", "[REDACTED:XAI_KEY]"),
        ("github_token", r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b", "[REDACTED:GITHUB_TOKEN]"),
        ("github_pat", r"\bgithub_pat_[A-Za-z0-9_]{20,}\b", "[REDACTED:GITHUB_PAT]"),
        ("slack_token", r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b", "[REDACTED:SLACK_TOKEN]"),
        ("slack_webhook", r"https://hooks\.slack\.com/services/[A-Za-z0-9/_-]{16,}", "[REDACTED:SLACK_WEBHOOK]"),
        ("aws_access_key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", "[REDACTED:AWS_ACCESS_KEY]"),
        ("google_api_key", r"\bAIza[0-9A-Za-z_-]{30,45}\b", "[REDACTED:GOOGLE_API_KEY]"),
        ("google_oauth", r"\bya29\.[0-9A-Za-z_-]{20,}\b", "[REDACTED:GOOGLE_OAUTH]"),
        ("gitlab_token", r"\bglpat-[A-Za-z0-9_-]{16,}\b", "[REDACTED:GITLAB_TOKEN]"),
        ("hf_token", r"\bhf_[A-Za-z0-9]{20,}\b", "[REDACTED:HF_TOKEN]"),
        ("groq_key", r"\bgsk_[A-Za-z0-9]{20,}\b", "[REDACTED:GROQ_KEY]"),
        ("npm_token", r"\bnpm_[A-Za-z0-9]{20,}\b", "[REDACTED:NPM_TOKEN]"),
        ("pypi_token", r"\bpypi-[A-Za-z0-9_-]{20,}\b", "[REDACTED:PYPI_TOKEN]"),
        ("sendgrid_key", r"\bSG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}\b", "[REDACTED:SENDGRID_KEY]"),
        ("telegram_bot", r"\b\d{8,12}:[A-Za-z0-9_-]{35}\b", "[REDACTED:TELEGRAM_TOKEN]"),
        (
            "discord_token",
            r"\b[MN][A-Za-z\d]{23,26}\.[A-Za-z\d_-]{6}\.[A-Za-z\d_-]{27,38}\b",
            "[REDACTED:DISCORD_TOKEN]",
        ),
        ("jwt", r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b", "[REDACTED:JWT]"),
    ];
    table
        .iter()
        .map(|(name, pattern, replacement)| TokenRule { name, pattern: rx(pattern), replacement })
        .collect()
});

static AUTH_HINT: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)(?:authorization|x-api-key|api-key|bearer|x-auth-token)"));

static ASSIGNMENT_HINT: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)(?:api_key|secret_key|access_key|auth_token|access_token|refresh_token|",
        r"session_token|client_token|private_key|password|passwd|client_secret|",
        r"webhook_secret|signing_secret|token|_authtoken|bot_token|memory_token)"
    ))
});

static CLI_SECRET_FLAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r#"(?i)(--(?:password|passwd|api-key|token|secret|auth-token)(?:=|[ \t]+))([^\s'"`]{6,})"#)
});

static BEARER_PATTERN: LazyLock<Regex> = LazyLock::new(|| rx(r"(?i)(\bbearer[ \t]+)([A-Za-z0-9._~+/=-]{16,})"));

static AUTH_HEADER_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r#"(?i)((?:\\*["'])?\b(?:authorization|x-api-key|api-key|x-auth-token)\b(?:\\*["'])?[ \t]*[:=][ \t]*(?:\\*["'])?"#,
        r"(?:(?:bearer|basic|token)[ \t]+)?)([A-Za-z0-9._~+/=-]{12,})"
    ))
});

static ASSIGNMENT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r#"(?i)((?:\\*["'])?(?:\b[A-Z0-9_]*(?:API_KEY|SECRET_KEY|ACCESS_KEY|AUTH_TOKEN|ACCESS_TOKEN|"#,
        r"REFRESH_TOKEN|SESSION_TOKEN|CLIENT_TOKEN|PRIVATE_KEY|PASSWORD|PASSWD|CLIENT_SECRET|",
        r"WEBHOOK_SECRET|SIGNING_SECRET|BOT_TOKEN|MEMORY_TOKEN|TOKEN)\b|_authToken)",
        r#"(?:\\*["'])?[ \t]*[:=][ \t]*(?:\\*["'])?)([^\s'",;}{\\]{6,})"#
    ))
});

static URL_CRED_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"([a-zA-Z][a-zA-Z0-9+.-]*://[^/\s:@,]+:)([^\s/,]+)(@[A-Za-z0-9._-]+(?::\d+)?(?:/|\b|$))")
});

static STRICT_CODE_EXPR_RE: LazyLock<StrRegex> = LazyLock::new(|| {
    StrRegex::new(concat!(
        r"^(?:None|True|False|null|true|false|undefined|",
        r"(?:os|sys|args|self|cfg|cloud|secrets)\.[A-Za-z0-9_.()]+|",
        r"[A-Za-z_][A-Za-z0-9_.]*\([^)]*\)|",
        r"\[REDACTED:[^\]]+\])$"
    ))
    .expect("strict code expression pattern")
});

static CODE_CALL_RE: LazyLock<StrRegex> = LazyLock::new(|| {
    StrRegex::new(concat!(
        r"^&?[A-Za-z_][A-Za-z0-9_]*(?:(?:::|\.)[A-Za-z_][A-Za-z0-9_]*)*",
        r"\((?:&?[A-Za-z_][A-Za-z0-9_.:]*(?:,&?[A-Za-z_][A-Za-z0-9_.:]*)*)?\)?",
        r"(?:\.[A-Za-z_][A-Za-z0-9_]*(?:\((?:&?[A-Za-z_][A-Za-z0-9_.:]*)?\))?)*\??\)?$"
    ))
    .expect("code call pattern")
});

static CODE_TYPE_RE: LazyLock<StrRegex> = LazyLock::new(|| {
    StrRegex::new(r"^&?(?:String|str|bool|Self|(?:Option|Vec|Arc|Box)<[A-Za-z0-9_:<>&']*>)\)?$")
        .expect("code type pattern")
});

static STRING_LITERAL_RE: LazyLock<StrRegex> =
    LazyLock::new(|| StrRegex::new(r#""((?:[^"\\]|\\.)*)"|'([^']*)'"#).expect("string literal pattern"));

static ENV_VAR_NAME_RE: LazyLock<StrRegex> =
    LazyLock::new(|| StrRegex::new(r"^[A-Z][A-Z0-9_]*$").expect("environment variable name pattern"));

static LOWER_IDENT_RE: LazyLock<StrRegex> =
    LazyLock::new(|| StrRegex::new(r"^[a-z_][a-z_]*$").expect("identifier pattern"));

static EXTRA_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    crate::config::env_str("TABULARIUM_REDACT_EXTRA_PATTERNS")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| Regex::new(line).ok())
        .collect()
});

pub const SECRET_FILENAME_PATTERNS: [&str; 24] = [
    ".env",
    ".env.*",
    ".netrc",
    ".npmrc",
    ".pgpass",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "*.jks",
    "*.tfstate",
    "*.tfstate.*",
    "kubeconfig",
    "id_rsa*",
    "id_ed25519*",
    "id_ecdsa*",
    "*credentials*",
    "*credential*",
    "*secret*",
    "*oauth*",
    "*auth-state*",
    "auth.json",
    "cookies*",
    "rclone.conf",
];

pub fn is_secret_filename(filename: &str) -> bool {
    let lowered = filename.to_lowercase();
    SECRET_FILENAME_PATTERNS.iter().any(|pattern| fnmatch(&lowered, pattern))
}

pub fn is_binary_sample(sample: &[u8]) -> bool {
    let window = &sample[..sample.len().min(8192)];
    memchr::memchr(0, window).is_some()
}

fn is_non_secret_placeholder(value: &[u8], code_scan: bool) -> bool {
    let decoded = String::from_utf8_lossy(value);
    let trimmed = py_strip(&decoded);
    let stripped = trimmed.trim_matches(|c| c == '\'' || c == '"' || c == '`');
    let lowered = stripped.to_lowercase();
    if stripped.is_empty() || lowered.starts_with("[redacted:") || STRICT_CODE_EXPR_RE.is_match(stripped) {
        return true;
    }
    if matches!(lowered.as_str(), "changeme" | "placeholder" | "your_token" | "your_api_key" | "your_token_here") {
        return true;
    }
    code_scan
        && (stripped.starts_with('$')
            || stripped.starts_with('{')
            || stripped.starts_with('<')
            || stripped.ends_with('}')
            || LOWER_IDENT_RE.is_match(trimmed))
}

fn is_source_code_value(caps: &Captures, text: &[u8]) -> bool {
    if caps[1].trim_ascii_end().ends_with(b"\"") || caps[1].trim_ascii_end().ends_with(b"'") {
        return false;
    }
    let Some(value) = caps.get(2) else {
        return false;
    };
    let rest_of_line = String::from_utf8_lossy(statement_from(&text[value.start()..]));
    let value = String::from_utf8_lossy(value.as_bytes());
    (CODE_CALL_RE.is_match(&value) || CODE_TYPE_RE.is_match(&value))
        && STRING_LITERAL_RE.captures_iter(&rest_of_line).all(|literal| {
            let content = literal.get(1).or_else(|| literal.get(2)).map_or("", |content| content.as_str());
            ENV_VAR_NAME_RE.is_match(content)
        })
}

fn statement_from(text: &[u8]) -> &[u8] {
    let mut open_parentheses = 0i64;
    let mut end = 0;
    for (index, line) in text.split_inclusive(|&byte| byte == b'\n').take(20).enumerate() {
        end += line.len();
        open_parentheses += line.iter().filter(|&&byte| byte == b'(').count() as i64;
        open_parentheses -= line.iter().filter(|&&byte| byte == b')').count() as i64;
        if open_parentheses <= 0 || index == 19 {
            break;
        }
    }
    &text[..end]
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    memmem::find(haystack, needle).is_some()
}

fn keep_or_redact(caps: &Captures) -> Vec<u8> {
    let prefix = &caps[1];
    let value = &caps[2];
    if is_non_secret_placeholder(value, false) {
        return caps[0].to_vec();
    }
    let mut out = prefix.to_vec();
    out.extend_from_slice(b"[REDACTED:SECRET]");
    out
}

fn apply<'a>(current: Cow<'a, [u8]>, pattern: &Regex, replacement: &[u8]) -> Cow<'a, [u8]> {
    match pattern.replace_all(&current, replacement) {
        Cow::Borrowed(_) => current,
        Cow::Owned(changed) => Cow::Owned(changed),
    }
}

fn apply_with<'a>(current: Cow<'a, [u8]>, pattern: &Regex, replacer: fn(&Captures) -> Vec<u8>) -> Cow<'a, [u8]> {
    match pattern.replace_all(&current, replacer) {
        Cow::Borrowed(_) => current,
        Cow::Owned(changed) => Cow::Owned(changed),
    }
}

pub fn redact_bytes(data: &[u8]) -> Cow<'_, [u8]> {
    let mut cleaned: Cow<[u8]> = Cow::Borrowed(data);
    if data.is_empty() {
        return cleaned;
    }
    if contains(&cleaned, b"PRIVATE KEY") {
        cleaned = apply(cleaned, &PRIVATE_KEY_PATTERN, b"[REDACTED:PRIVATE_KEY]");
    }
    if TOKEN_HINT.is_match(&cleaned) || memchr::memchr(b':', &cleaned).is_some() {
        for rule in TOKEN_PATTERNS.iter() {
            cleaned = apply(cleaned, &rule.pattern, rule.replacement.as_bytes());
        }
    }
    if contains(&cleaned, b"://") && memchr::memchr(b'@', &cleaned).is_some() {
        cleaned = apply(cleaned, &URL_CRED_PATTERN, b"${1}[REDACTED:URL_PASS]${3}");
    }
    if AUTH_HINT.is_match(&cleaned) {
        cleaned = apply(cleaned, &AUTH_HEADER_PATTERN, b"${1}[REDACTED:AUTH]");
        cleaned = apply(cleaned, &BEARER_PATTERN, b"${1}[REDACTED:BEARER]");
    }
    if contains(&cleaned, b"--") {
        cleaned = apply_with(cleaned, &CLI_SECRET_FLAG_RE, keep_or_redact);
    }
    if ASSIGNMENT_HINT.is_match(&cleaned) {
        cleaned = apply_with(cleaned, &ASSIGNMENT_PATTERN, keep_or_redact);
    }
    for extra in EXTRA_PATTERNS.iter() {
        cleaned = apply(cleaned, extra, b"[REDACTED:CUSTOM]");
    }
    cleaned
}

pub fn redact_secrets(text: &str) -> String {
    match redact_bytes(text.as_bytes()) {
        Cow::Borrowed(_) => text.to_string(),
        Cow::Owned(bytes) => String::from_utf8(bytes).unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned()),
    }
}

pub fn redact_text_bytes(data: &[u8]) -> Cow<'_, [u8]> {
    if data.is_empty() || is_binary_sample(data) {
        return Cow::Borrowed(data);
    }
    redact_bytes(data)
}

fn redact_json_value(value: Value, depth: usize) -> Value {
    match value {
        Value::String(text) => {
            if depth < 4 {
                let trimmed = py_strip(&text);
                let looks_nested = (trimmed.starts_with('{') && trimmed.ends_with('}'))
                    || (trimmed.starts_with('[') && trimmed.ends_with(']'));
                if looks_nested {
                    if let Some(nested) = pyjson::parse(trimmed) {
                        return Value::String(pyjson::compact(&redact_json_value(nested, depth + 1)));
                    }
                }
            }
            Value::String(redact_secrets(&text))
        }
        Value::Array(items) => Value::Array(items.into_iter().map(|item| redact_json_value(item, depth)).collect()),
        Value::Object(map) => {
            Value::Object(map.into_iter().map(|(key, item)| (key, redact_json_value(item, depth))).collect())
        }
        other => other,
    }
}

pub fn redact_json_row(row_json: &str) -> String {
    if row_json.is_empty() {
        return String::new();
    }
    match pyjson::parse(row_json) {
        Some(parsed) => redact_secrets(&pyjson::compact(&redact_json_value(parsed, 0))),
        None => redact_secrets(row_json),
    }
}

pub fn scan_for_secrets(text: &str) -> Vec<&'static str> {
    let bytes = text.as_bytes();
    let mut hits = Vec::new();
    if text.is_empty() {
        return hits;
    }
    if text.contains("PRIVATE KEY") && PRIVATE_KEY_PATTERN.is_match(bytes) {
        hits.push("private_key");
    }
    if TOKEN_HINT.is_match(bytes) || text.contains(':') {
        for rule in TOKEN_PATTERNS.iter() {
            if rule.pattern.is_match(bytes) {
                hits.push(rule.name);
            }
        }
    }
    if text.contains("://") && text.contains('@') && URL_CRED_PATTERN.is_match(bytes) {
        hits.push("url_credentials");
    }
    if AUTH_HINT.is_match(bytes) {
        if AUTH_HEADER_PATTERN.is_match(bytes) {
            hits.push("auth_header");
        }
        if BEARER_PATTERN.is_match(bytes) {
            hits.push("bearer_token");
        }
    }
    if ASSIGNMENT_HINT.is_match(bytes)
        && ASSIGNMENT_PATTERN
            .captures_iter(bytes)
            .any(|caps| !is_non_secret_placeholder(&caps[2], true) && !is_source_code_value(&caps, bytes))
    {
        hits.push("secret_assignment");
    }
    hits
}

const SCAN_SKIP_DIRS: [&str; 9] =
    [".git", "__pycache__", ".venv", "venv", "node_modules", ".pytest_cache", ".mypy_cache", ".ruff_cache", "target"];
const SCAN_SKIP_SUFFIXES: [&str; 9] = ["pyc", "pyo", "so", "dylib", "dll", "exe", "o", "a", "rlib"];

fn skipped_suffix(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| SCAN_SKIP_SUFFIXES.contains(&ext.to_lowercase().as_str()))
        .unwrap_or(false)
}

fn collect_scan_candidates(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    let mut subdirs = Vec::new();
    for entry in entries {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        let name = entry.file_name().to_string_lossy().to_string();
        if kind.is_dir() {
            if !SCAN_SKIP_DIRS.contains(&name.as_str()) {
                subdirs.push(path);
            }
        } else if !skipped_suffix(&path) {
            out.push(path);
        }
    }
    for sub in subdirs {
        collect_scan_candidates(&sub, out);
    }
}

pub fn scan_path_for_secrets(target: &Path) -> Value {
    let mut candidates = Vec::new();
    if target.is_file() {
        candidates.push(target.to_path_buf());
    } else {
        collect_scan_candidates(target, &mut candidates);
    }
    let mut findings = Vec::new();
    let mut scanned = 0u64;
    for path in candidates {
        if skipped_suffix(&path) {
            continue;
        }
        let Ok(raw) = std::fs::read(&path) else { continue };
        if is_binary_sample(&raw[..raw.len().min(4096)]) {
            continue;
        }
        scanned += 1;
        let text = String::from_utf8_lossy(&raw);
        let rules = scan_for_secrets(&text);
        if !rules.is_empty() {
            findings.push(serde_json::json!({"path": path.to_string_lossy(), "rules": rules}));
        }
    }
    serde_json::json!({"scanned_files": scanned, "findings": findings})
}
