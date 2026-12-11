use std::env;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPO: &str = "Deikus-LXXVII/tabularium";

pub const INTERVAL: u64 = 900;
pub const FULL_SCAN_EVERY: f64 = 24.0 * 3600.0;
pub const MARK_COLUMNS: [&str; 2] = ["updated_at", "time_updated"];
pub const CHUNK: usize = 1 << 20;
pub const PACK_AFTER: f64 = 24.0 * 3600.0;
pub const PACK_VERSIONS_AFTER: f64 = 3600.0;
pub const PACK_EVERY: f64 = 3600.0;
pub const PACK_LEVEL: i32 = 3;
pub const PACK_MIN: u64 = 4096;
pub const SYNC_ZSTD_LEVEL: i32 = 3;
pub const DELTA_MIN: u64 = 1 << 20;
pub const DELTA_MAX: u64 = 1 << 30;
pub const KEYFRAME_EVERY: usize = 24;
pub const DELTA_SHARE: f64 = 0.5;
pub const DELTA_MAGIC: &[u8] = b"TBDELTA1";
pub const LEGACY_DELTA_MAGICS: [&[u8]; 1] = [b"MADELTA1"];
pub const DEFAULT_DEBOUNCE_SEC: u64 = 180;
pub const SAFETY_SWEEP_SEC: u64 = 6 * 3600;
pub const LOG_ROTATE_BYTES: u64 = 5 * 1024 * 1024;

pub const DEFAULT_SECRET_SKIPS: [&str; 11] = [
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "*oauth*",
    "*token*",
    "*auth-state*",
    "*credential*",
    "*secret*",
    "*.db-shm",
    "*.lock",
];

pub fn env_str(key: &str) -> String {
    env::var(key).map(|value| value.trim().to_string()).unwrap_or_default()
}

pub fn env_flag(key: &str, default: bool) -> bool {
    let raw = env_str(key).to_lowercase();
    if raw.is_empty() {
        return default;
    }
    matches!(raw.as_str(), "1" | "true" | "yes")
}

pub fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

pub fn expand_user(raw: &str) -> PathBuf {
    if raw == "~" {
        return home();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home().join(rest);
    }
    PathBuf::from(raw)
}

pub fn default_root() -> PathBuf {
    let base = match env::var("XDG_DATA_HOME") {
        Ok(value) if !value.is_empty() => PathBuf::from(value),
        _ => home().join(".local/share"),
    };
    base.join("tabularium")
}

pub fn root() -> PathBuf {
    let raw = env_str("TABULARIUM_DATA_DIR");
    if raw.is_empty() {
        default_root()
    } else {
        expand_user(&raw)
    }
}

pub fn default_remote() -> String {
    env_str("TABULARIUM_REMOTE")
}

pub fn default_memory_url() -> String {
    let raw = env_str("TABULARIUM_SERVER_URL");
    if raw.is_empty() {
        "http://127.0.0.1:8742".to_string()
    } else {
        raw
    }
}

pub fn redact_ingest() -> bool {
    let raw = env_str("TABULARIUM_REDACT_INGEST").to_lowercase();
    !matches!(raw.as_str(), "0" | "false" | "no")
}

pub static FSYNC_FILES: LazyLock<bool> = LazyLock::new(|| env_flag("TABULARIUM_FSYNC", false));

pub fn keychain_service() -> String {
    let raw = env_str("TABULARIUM_KEYCHAIN_SERVICE");
    if raw.is_empty() {
        "tabularium-token".to_string()
    } else {
        raw
    }
}

pub fn launchd_label() -> String {
    let raw = env_str("TABULARIUM_LAUNCHD_LABEL");
    if raw.is_empty() {
        "io.tabularium.archive".to_string()
    } else {
        raw
    }
}

pub fn update_label() -> String {
    let raw = env_str("TABULARIUM_UPDATE_LABEL");
    if raw.is_empty() {
        "io.tabularium.update".to_string()
    } else {
        raw
    }
}

pub fn debounce_sec() -> u64 {
    env_str("TABULARIUM_DEBOUNCE_SEC").parse().unwrap_or(DEFAULT_DEBOUNCE_SEC)
}

pub fn is_sha1_name(name: &str) -> bool {
    name.len() == 40 && name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Clone, Debug)]
pub struct FileSource {
    pub name: String,
    pub root: PathBuf,
    pub skip: Vec<String>,
    pub prune: Vec<String>,
    pub only: Vec<String>,
}

impl FileSource {
    pub fn new(name: &str, root: impl AsRef<Path>) -> Self {
        Self {
            name: name.to_string(),
            root: root.as_ref().to_path_buf(),
            skip: Vec::new(),
            prune: Vec::new(),
            only: Vec::new(),
        }
    }

    pub fn skip(mut self, patterns: &[&str]) -> Self {
        self.skip.extend(patterns.iter().map(|p| p.to_string()));
        self
    }

    pub fn prune(mut self, patterns: &[&str]) -> Self {
        self.prune.extend(patterns.iter().map(|p| p.to_string()));
        self
    }

    pub fn only(mut self, patterns: &[&str]) -> Self {
        self.only.extend(patterns.iter().map(|p| p.to_string()));
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct DbSource {
    pub name: String,
    pub path: PathBuf,
    pub tables: Vec<String>,
    pub skip: Vec<String>,
    pub marks: Vec<(String, String)>,
    pub omit_columns: Vec<(String, Vec<String>)>,
    pub event_table: Option<String>,
    pub event_driven_tables: Vec<String>,
    pub active_threads_query: Option<String>,
}

impl DbSource {
    pub fn new(name: &str, path: impl AsRef<Path>, tables: &[&str]) -> Self {
        Self {
            name: name.to_string(),
            path: path.as_ref().to_path_buf(),
            tables: tables.iter().map(|t| t.to_string()).collect(),
            ..Default::default()
        }
    }
}

pub const FORNAX_SOURCE: &str = "fornax-experiments";

pub fn file_sources() -> Vec<FileSource> {
    let home = home();
    let skips = &DEFAULT_SECRET_SKIPS[..];
    let mut sqlite_skips: Vec<&str> = DEFAULT_SECRET_SKIPS.to_vec();
    sqlite_skips.extend(["*.sqlite", "*.sqlite-*"]);
    let gemini_prune = ["scratch", ".scratch", "bin", "builtin", "cache", "crashes", "updater"];
    let mut sources = vec![
        FileSource::new("claude", home.join(".claude/projects")).skip(skips),
        FileSource::new("claude-file-history", home.join(".claude/file-history")).skip(skips),
        FileSource::new("claude-plans", home.join(".claude/plans")).skip(skips),
        FileSource::new("claude-tasks", home.join(".claude/tasks")).skip(skips),
        FileSource::new("claude-paste-cache", home.join(".claude/paste-cache")).skip(skips),
        FileSource::new("claude-uploads", home.join(".claude/uploads")).skip(skips),
        FileSource::new("t3code-provider-logs", home.join(".t3/userdata/logs/provider")).skip(skips),
        FileSource::new("t3code-attachments", home.join(".t3/userdata/attachments")).skip(skips),
        FileSource::new("t3code-terminals", home.join(".t3/userdata/logs/terminals")).skip(skips),
        FileSource::new("t3code-browser-artifacts", home.join(".t3/userdata/browser-artifacts")).skip(skips),
        FileSource::new("t3code-metadata", home.join(".t3/userdata"))
            .only(&["model-manifest.json", "usage-summary-cache-v1.json", "usage-model-rates.json"])
            .prune(&["*"]),
        FileSource::new("t3code-antigravity", home.join(".t3/userdata/providers/antigravity"))
            .skip(skips)
            .prune(&["scratch", "bin", "builtin", "cache", "crashes", "updater"]),
        FileSource::new("opencode-tool-output", home.join(".local/share/opencode/tool-output")).skip(skips),
        FileSource::new("opencode-shell", home.join(".local/share/opencode/shell")).skip(skips),
        FileSource::new("grok", home.join(".grok/sessions")).skip(&sqlite_skips),
        FileSource::new("grok-memory", home.join(".grok/memory-v2")).skip(&sqlite_skips),
    ];
    for directory in ["antigravity", "antigravity-cli", "antigravity-ide"] {
        sources.push(
            FileSource::new(&format!("gemini-{directory}"), home.join(".gemini").join(directory))
                .skip(skips)
                .prune(&gemini_prune),
        );
    }
    sources.extend([
        FileSource::new("codex-sessions", home.join(".codex/sessions")).skip(skips),
        FileSource::new("codex-archived-sessions", home.join(".codex/archived_sessions")).skip(skips),
        FileSource::new("codex-index", home.join(".codex"))
            .only(&["session_index.jsonl", "history.jsonl"])
            .prune(&["*"]),
        FileSource::new(FORNAX_SOURCE, home.join(".local/share/fornax/experiments")).skip(skips),
    ]);
    sources
}

pub fn db_sources() -> Vec<DbSource> {
    let home = home();
    let t3_tables = [
        "orchestration_v2_projection_*",
        "projection_*",
        "orchestration_v2_events",
        "orchestration_events",
        "orchestration_v2_thread_launch_workflows",
        "orchestration_command_receipts",
        "orchestration_v2_command_receipts",
        "orchestration_v2_effect_outbox",
        "orchestration_v2_turn_item_positions",
        "scheduled_tasks",
        "agent_feedback",
        "mcp_app_model_context",
        "pull_request_review_guides",
        "pull_request_files_viewed",
        "provider_session_runtime",
        "task_folders",
        "workflow_runs",
        "workflow_steps",
        "workflow_waits",
        "workflow_mail",
        "workflow_marks",
        "workflow_signals",
        "workflow_triggers",
        "workflow_store",
        "workflow_run_references",
        "workflow_pool_places",
        "workflow_opened_run_receipts",
    ];
    let mut t3 = DbSource::new("t3code", home.join(".t3/userdata/statev2.sqlite"), &t3_tables);
    t3.skip = vec!["orchestration_v2_projection_metadata".to_string()];
    t3.marks = vec![
        ("orchestration_events".to_string(), "sequence".to_string()),
        ("orchestration_command_receipts".to_string(), "result_sequence".to_string()),
    ];
    t3.omit_columns = vec![
        ("scheduled_tasks".to_string(), vec!["webhook_token".to_string(), "webhook_secret".to_string()]),
        ("workflow_waits".to_string(), vec!["token".to_string()]),
    ];
    t3.event_table = Some("orchestration_events".to_string());
    t3.event_driven_tables = vec!["orchestration_v2_projection_*".to_string()];
    t3.active_threads_query = Some(
        "select distinct thread_id from orchestration_v2_projection_runs \
         where status in ('queued', 'preparing', 'starting', 'running', 'waiting')"
            .to_string(),
    );
    vec![
        t3,
        DbSource::new(
            "codex-thread-history",
            home.join(".codex/thread_history_1.sqlite"),
            &["thread_turns", "thread_items", "thread_history_projection_state", "thread_realtime_items"],
        ),
        DbSource::new(
            "codex-state",
            home.join(".codex/state_5.sqlite"),
            &[
                "threads",
                "thread_dynamic_tools",
                "thread_spawn_edges",
                "thread_sections",
                "thread_attachments",
                "thread_read_receipts",
                "projects",
                "project_roots",
                "session_model_ids",
                "guardian_review_feedback",
            ],
        ),
        DbSource::new("codex-goals", home.join(".codex/goals_1.sqlite"), &["thread_goal*"]),
        DbSource::new("codex-queue", home.join(".codex/queue_1.sqlite"), &["queued_*"]),
        DbSource::new("codex-memories", home.join(".codex/memories_1.sqlite"), &["stage1_outputs", "jobs"]),
        DbSource::new(
            "codex-app",
            home.join(".codex/sqlite/codex-dev.db"),
            &["local_thread_catalog*", "thread_timeline_ledger", "inbox_items", "automations", "automation_runs"],
        ),
        DbSource::new(
            "opencode",
            home.join(".local/share/opencode/opencode.db"),
            &[
                "session",
                "session_v2",
                "session_message",
                "session_part",
                "session_inbox",
                "message",
                "part",
                "todo",
                "project",
                "project_directory",
                "workspace",
                "worktree",
                "event",
                "instruction_blob",
                "instruction_entry",
                "blob",
                "blob_ref",
                "job",
                "schedule",
            ],
        ),
    ]
}
