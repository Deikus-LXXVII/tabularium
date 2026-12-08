"""Pipeline-wide secret scrubbing applied at ingestion, catalog export, and server ingest."""

import fnmatch
import json
import os
import re
from pathlib import Path

PRIVATE_KEY_PATTERN = re.compile(
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)"
)

TOKEN_HINT = re.compile(
    r"(?:sk-ant-|sk-|sk_live_|sk_test_|rk_live_|rk_test_|pk_live_|whsec_|xai-|"
    r"ghp_|gho_|ghu_|ghs_|ghr_|github_pat_|xox[baprs]-|hooks\.slack\.com/services/|"
    r"AKIA|ASIA|AIza|glpat-|hf_|gsk_|npm_|pypi-|SG\.|eyJ|ya29\.|-----BEGIN)"
)

TOKEN_PATTERNS: tuple[tuple[str, re.Pattern[str], str], ...] = (
    ("anthropic_key", re.compile(r"\bsk-ant-[A-Za-z0-9_-]{16,}\b"), "[REDACTED:ANTHROPIC_KEY]"),
    ("api_key", re.compile(r"\bsk-(?:proj-|svcacct-|admin-|live-|test-)?[A-Za-z0-9_-]{20,}\b"), "[REDACTED:API_KEY]"),
    ("stripe_key", re.compile(r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}\b"), "[REDACTED:STRIPE_KEY]"),
    ("stripe_webhook", re.compile(r"\bwhsec_[A-Za-z0-9]{16,}\b"), "[REDACTED:STRIPE_WEBHOOK]"),
    ("xai_key", re.compile(r"\bxai-[A-Za-z0-9_-]{20,}\b"), "[REDACTED:XAI_KEY]"),
    ("github_token", re.compile(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b"), "[REDACTED:GITHUB_TOKEN]"),
    ("github_pat", re.compile(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b"), "[REDACTED:GITHUB_PAT]"),
    ("slack_token", re.compile(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b"), "[REDACTED:SLACK_TOKEN]"),
    ("slack_webhook", re.compile(r"https://hooks\.slack\.com/services/[A-Za-z0-9/_-]{16,}"), "[REDACTED:SLACK_WEBHOOK]"),
    ("aws_access_key", re.compile(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"), "[REDACTED:AWS_ACCESS_KEY]"),
    ("google_api_key", re.compile(r"\bAIza[0-9A-Za-z_-]{30,45}\b"), "[REDACTED:GOOGLE_API_KEY]"),
    ("google_oauth", re.compile(r"\bya29\.[0-9A-Za-z_-]{20,}\b"), "[REDACTED:GOOGLE_OAUTH]"),
    ("gitlab_token", re.compile(r"\bglpat-[A-Za-z0-9_-]{16,}\b"), "[REDACTED:GITLAB_TOKEN]"),
    ("hf_token", re.compile(r"\bhf_[A-Za-z0-9]{20,}\b"), "[REDACTED:HF_TOKEN]"),
    ("groq_key", re.compile(r"\bgsk_[A-Za-z0-9]{20,}\b"), "[REDACTED:GROQ_KEY]"),
    ("npm_token", re.compile(r"\bnpm_[A-Za-z0-9]{20,}\b"), "[REDACTED:NPM_TOKEN]"),
    ("pypi_token", re.compile(r"\bpypi-[A-Za-z0-9_-]{20,}\b"), "[REDACTED:PYPI_TOKEN]"),
    ("sendgrid_key", re.compile(r"\bSG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}\b"), "[REDACTED:SENDGRID_KEY]"),
    ("telegram_bot", re.compile(r"\b\d{8,12}:[A-Za-z0-9_-]{35}\b"), "[REDACTED:TELEGRAM_TOKEN]"),
    ("discord_token", re.compile(r"\b[MN][A-Za-z\d]{23,26}\.[A-Za-z\d_-]{6}\.[A-Za-z\d_-]{27,38}\b"), "[REDACTED:DISCORD_TOKEN]"),
    ("jwt", re.compile(r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b"), "[REDACTED:JWT]"),
)

AUTH_HINT = re.compile(r"(?i)(?:authorization|x-api-key|api-key|bearer|x-auth-token)")
ASSIGNMENT_HINT = re.compile(
    r"(?i)(?:api_key|secret_key|access_key|auth_token|access_token|refresh_token|"
    r"session_token|client_token|private_key|password|passwd|client_secret|"
    r"webhook_secret|signing_secret|token|_authtoken|bot_token|memory_token)"
)
CLI_SECRET_FLAG_RE = re.compile(
    r"(?i)(--(?:password|passwd|api-key|token|secret|auth-token)(?:=|[ \t]+))([^\s'\"`]{6,})"
)

BEARER_PATTERN = re.compile(r"(?i)(\bbearer[ \t]+)([A-Za-z0-9._~+/=-]{16,})")

AUTH_HEADER_PATTERN = re.compile(
    r"(?i)((?:\\*[\"'])?\b(?:authorization|x-api-key|api-key|x-auth-token)\b(?:\\*[\"'])?[ \t]*[:=][ \t]*(?:\\*[\"'])?"
    r"(?:(?:bearer|basic|token)[ \t]+)?)([A-Za-z0-9._~+/=-]{12,})"
)

ASSIGNMENT_PATTERN = re.compile(
    r"(?i)((?:\\*[\"'])?(?:\b[A-Z0-9_]*(?:API_KEY|SECRET_KEY|ACCESS_KEY|AUTH_TOKEN|ACCESS_TOKEN|"
    r"REFRESH_TOKEN|SESSION_TOKEN|CLIENT_TOKEN|PRIVATE_KEY|PASSWORD|PASSWD|CLIENT_SECRET|"
    r"WEBHOOK_SECRET|SIGNING_SECRET|BOT_TOKEN|MEMORY_TOKEN|TOKEN)\b|_authToken)"
    r"(?:\\*[\"'])?[ \t]*[:=][ \t]*(?:\\*[\"'])?)([^\s'\",;}{\\]{6,})"
)

URL_CRED_PATTERN = re.compile(
    r"([a-zA-Z][a-zA-Z0-9+.-]*://[^/\s:@,]+:)([^\s/,]+)(@[A-Za-z0-9._-]+(?::\d+)?(?:/|\b|$))"
)

SECRET_FILENAME_PATTERNS: tuple[str, ...] = (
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
)

STRICT_CODE_EXPR_RE = re.compile(
    r"^(?:None|True|False|null|true|false|undefined|"
    r"(?:os|sys|args|self|cfg|cloud|secrets)\.[A-Za-z0-9_.()]+|"
    r"[A-Za-z_][A-Za-z0-9_.]*\([^)]*\)|"
    r"\[REDACTED:[^\]]+\])$"
)

_EXTRA_PATTERNS: tuple[re.Pattern[str], ...] | None = None


def _load_extra_patterns() -> tuple[re.Pattern[str], ...]:
    global _EXTRA_PATTERNS
    if _EXTRA_PATTERNS is not None:
        return _EXTRA_PATTERNS
    raw = os.environ.get("TABULARIUM_REDACT_EXTRA_PATTERNS", "").strip()
    compiled: list[re.Pattern[str]] = []
    if raw:
        for line in raw.splitlines():
            pat = line.strip()
            if pat:
                try:
                    compiled.append(re.compile(pat))
                except re.error:
                    continue
    _EXTRA_PATTERNS = tuple(compiled)
    return _EXTRA_PATTERNS


def is_secret_filename(filename: str) -> bool:
    lowered = filename.lower()
    return any(fnmatch.fnmatch(lowered, pat) for pat in SECRET_FILENAME_PATTERNS)


def is_binary_sample(sample: bytes) -> bool:
    return b"\x00" in sample[:8192]


def _is_non_secret_placeholder(value: str, code_scan: bool = False) -> bool:
    stripped = value.strip().strip("'\"`")
    lowered = stripped.lower()
    if not stripped:
        return True
    if lowered.startswith("[redacted:"):
        return True
    if STRICT_CODE_EXPR_RE.match(stripped):
        return True
    if lowered in ("changeme", "placeholder", "your_token", "your_api_key", "your_token_here"):
        return True
    if code_scan and (
        stripped.startswith(("${", "$", "{", "<"))
        or stripped.endswith("}")
        or re.fullmatch(r"[a-z_][a-z_]*", value.strip())
    ):
        return True
    return False


def _replace_assignment(match: re.Match[str]) -> str:
    prefix, value = match.group(1), match.group(2)
    if _is_non_secret_placeholder(value, code_scan=False):
        return match.group(0)
    return f"{prefix}[REDACTED:SECRET]"


def _replace_cli_flag(match: re.Match[str]) -> str:
    prefix, value = match.group(1), match.group(2)
    if _is_non_secret_placeholder(value, code_scan=False):
        return match.group(0)
    return f"{prefix}[REDACTED:SECRET]"


def redact_secrets(text: str) -> str:
    """Scrub credentials, tokens, private keys, CLI password flags, and URL passwords from text."""
    if not text:
        return text
    cleaned = text
    if "PRIVATE KEY" in cleaned:
        cleaned = PRIVATE_KEY_PATTERN.sub("[REDACTED:PRIVATE_KEY]", cleaned)
    if TOKEN_HINT.search(cleaned) or ":" in cleaned:
        for _, pattern, replacement in TOKEN_PATTERNS:
            cleaned = pattern.sub(replacement, cleaned)
    if "://" in cleaned and "@" in cleaned:
        cleaned = URL_CRED_PATTERN.sub(r"\1[REDACTED:URL_PASS]\3", cleaned)
    if AUTH_HINT.search(cleaned):
        cleaned = AUTH_HEADER_PATTERN.sub(r"\1[REDACTED:AUTH]", cleaned)
        cleaned = BEARER_PATTERN.sub(r"\1[REDACTED:BEARER]", cleaned)
    if "--" in cleaned:
        cleaned = CLI_SECRET_FLAG_RE.sub(_replace_cli_flag, cleaned)
    if ASSIGNMENT_HINT.search(cleaned):
        cleaned = ASSIGNMENT_PATTERN.sub(_replace_assignment, cleaned)
    for extra in _load_extra_patterns():
        cleaned = extra.sub("[REDACTED:CUSTOM]", cleaned)
    return cleaned


def _redact_json_value(value, depth: int = 0):
    if isinstance(value, str):
        if depth < 4:
            trimmed = value.strip()
            if (trimmed.startswith("{") and trimmed.endswith("}")) or (
                trimmed.startswith("[") and trimmed.endswith("]")
            ):
                try:
                    nested = json.loads(trimmed)
                    redacted_nested = _redact_json_value(nested, depth + 1)
                    return json.dumps(redacted_nested, ensure_ascii=False, separators=(",", ":"))
                except (json.JSONDecodeError, TypeError, ValueError):
                    pass
        return redact_secrets(value)
    if isinstance(value, list):
        return [_redact_json_value(item, depth) for item in value]
    if isinstance(value, dict):
        return {k: _redact_json_value(v, depth) for k, v in value.items()}
    return value


def redact_json_row(row_json: str) -> str:
    """Recursively scrub secrets inside nested JSON string fields (e.g. payload_json)."""
    if not row_json:
        return row_json
    try:
        parsed = json.loads(row_json)
    except json.JSONDecodeError:
        return redact_secrets(row_json)
    redacted = _redact_json_value(parsed, depth=0)
    serialized = json.dumps(redacted, ensure_ascii=False, separators=(",", ":"))
    return redact_secrets(serialized)


def redact_text_bytes(data: bytes, filename: str = "") -> bytes:
    """Scrub secrets from any non-binary payload using surrogateescape so invalid UTF-8 bytes never bypass scrubbing."""
    if not data or is_binary_sample(data):
        return data
    decoded = data.decode("utf-8", errors="surrogateescape")
    redacted = redact_secrets(decoded)
    return data if redacted == decoded else redacted.encode("utf-8", errors="surrogateescape")


def scan_for_secrets(text: str) -> list[str]:
    """Return names of matched secret rules without returning any secret values."""
    if not text:
        return []
    hits: list[str] = []
    if "PRIVATE KEY" in text and PRIVATE_KEY_PATTERN.search(text):
        hits.append("private_key")
    if TOKEN_HINT.search(text) or ":" in text:
        for name, pattern, _ in TOKEN_PATTERNS:
            if pattern.search(text):
                hits.append(name)
    if "://" in text and "@" in text and URL_CRED_PATTERN.search(text):
        hits.append("url_credentials")
    if AUTH_HINT.search(text):
        if AUTH_HEADER_PATTERN.search(text):
            hits.append("auth_header")
        if BEARER_PATTERN.search(text):
            hits.append("bearer_token")
    if ASSIGNMENT_HINT.search(text):
        for match in ASSIGNMENT_PATTERN.finditer(text):
            if not _is_non_secret_placeholder(match.group(2), code_scan=True):
                hits.append("secret_assignment")
                break
    return hits


SCAN_SKIP_DIRS = frozenset({
    ".git",
    "__pycache__",
    ".venv",
    "venv",
    "node_modules",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
})
SCAN_SKIP_SUFFIXES = frozenset({
    ".pyc",
    ".pyo",
    ".so",
    ".dylib",
    ".dll",
    ".exe",
    ".o",
    ".a",
})


def scan_path_for_secrets(target: Path) -> dict:
    findings: list[dict] = []
    scanned = 0
    if target.is_file():
        candidates = [target]
    else:
        candidates = []
        for dirpath, dirnames, filenames in os.walk(target):
            dirnames[:] = sorted(d for d in dirnames if d not in SCAN_SKIP_DIRS)
            for name in sorted(filenames):
                fp = Path(dirpath) / name
                if fp.suffix.lower() in SCAN_SKIP_SUFFIXES:
                    continue
                candidates.append(fp)

    for fp in candidates:
        if fp.suffix.lower() in SCAN_SKIP_SUFFIXES:
            continue
        try:
            raw = fp.read_bytes()
        except OSError:
            continue
        if is_binary_sample(raw[:4096]):
            continue
        scanned += 1
        text = raw.decode("utf-8", errors="surrogateescape")
        rules = scan_for_secrets(text)
        if rules:
            findings.append({"path": str(fp), "rules": rules})
    return {"scanned_files": scanned, "findings": findings}
