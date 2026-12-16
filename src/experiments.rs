use crate::catalog::{stringify_compact, sync_entity_chunks, ChunkMeta};
use crate::config::FORNAX_SOURCE;
use crate::pyjson::{self, get, py_str, truthy};
use crate::storage;
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub const EXPERIMENT_KIND: &str = "colab_experiment";

const ID_KEYS: [&str; 6] = ["experiment_id", "id", "job_id", "run_id", "session_id", "name"];
const ID_KEYS_SCHEMA_2: [&str; 6] = ["job_id", "experiment_id", "id", "run_id", "session_id", "name"];
const CARD_SCHEMA_WITH_JOB_IDS: i64 = 2;
const TITLE_KEYS: [&str; 5] = ["title", "name", "job", "script", "command"];
const TIME_KEYS: [&str; 6] = ["started_at", "created_at", "ts", "timestamp", "time", "finished_at"];
const DETAIL_KEYS: [(&str, &str); 35] = [
    ("experiment_id", "Experiment"),
    ("parent_experiment_id", "Parent experiment"),
    ("project", "Project"),
    ("project_id", "Project"),
    ("status", "Status"),
    ("outcome", "Outcome"),
    ("gpu", "GPU"),
    ("accelerator", "Accelerator"),
    ("high_mem", "High memory"),
    ("machine", "Machine"),
    ("runtime", "Runtime"),
    ("precision", "Precision"),
    ("micro_batch_size", "Micro batch size"),
    ("steps", "Steps"),
    ("expected_vram_gb", "Expected VRAM (GB)"),
    ("observed_peak_vram_gb", "Observed peak VRAM (GB)"),
    ("observed_gpu_util_avg", "Observed GPU utilisation (%)"),
    ("duration_sec", "Duration"),
    ("compute_units", "Compute units"),
    ("estimated_cu", "Estimated CU"),
    ("cu_estimate_basis", "CU estimate basis"),
    ("script_digest", "Script digest"),
    ("dataset_digest", "Dataset digest"),
    ("artifact_status", "Artifact status"),
    ("exit_code", "Exit code"),
    ("error", "Error"),
    ("crash", "Crash"),
    ("exception", "Exception"),
    ("diagnosis", "Diagnosis"),
    ("hint", "Hint"),
    ("hints", "Hint"),
    ("efficiency", "Efficiency"),
    ("fix", "Fix"),
    ("summary", "Summary"),
    ("schema", "Schema"),
];
const FAILED_STATUSES: [&str; 8] = ["failed", "failure", "crashed", "crash", "error", "oom", "timeout", "killed"];

pub const SESSION_LOST_STATUS: &str = "session_lost";
pub const CATEGORY_CODE: &str = "code";
pub const CATEGORY_INFRASTRUCTURE: &str = "infrastructure";
pub const INFRASTRUCTURE_FIX_HINT: &str = "Infrastructure failure, not a code failure: the Colab session ended while the job was running. Relaunch on a new session and resume from the last checkpoint instead of changing code.";

pub struct ExperimentStats {
    pub records: u64,
    pub upserted: u64,
    pub unchanged: u64,
}

fn experiments_dir(root: &Path) -> PathBuf {
    root.join("files").join(FORNAX_SOURCE)
}

pub fn has_archived_experiments(root: &Path) -> bool {
    !candidate_files(root).is_empty()
}

fn candidate_files(root: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = storage::walk_files(&experiments_dir(root))
        .into_iter()
        .filter(|path| {
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            name.ends_with(".jsonl") || name.ends_with(".json") || name.ends_with(".ndjson")
        })
        .collect();
    files.sort();
    files
}

fn first_text(record: &Map<String, Value>, keys: &[&str]) -> String {
    keys.iter()
        .map(|key| get(record, key))
        .find(|value| truthy(value) && !value.is_object() && !value.is_array())
        .map(py_str)
        .unwrap_or_default()
}

pub fn normalized_status(record: &Map<String, Value>) -> Value {
    let outcome = first_text(record, &["outcome"]).to_lowercase();
    let raw = match outcome.as_str() {
        "" => first_text(record, &["status", "state"]),
        "succeeded" => "completed".to_string(),
        _ => outcome,
    };
    if raw.is_empty() && first_text(record, &["event"]).to_lowercase().contains(SESSION_LOST_STATUS) {
        return json!(SESSION_LOST_STATUS);
    }
    if raw.is_empty() {
        let has_error = ["error", "crash", "exception"].iter().any(|key| truthy(get(record, key)));
        return if has_error { json!("failed") } else { Value::Null };
    }
    let lowered = raw.to_lowercase();
    if FAILED_STATUSES.iter().any(|status| lowered.contains(status)) {
        json!("failed")
    } else {
        json!(lowered)
    }
}

pub fn category_for_status(status: &str) -> &'static str {
    if status == SESSION_LOST_STATUS {
        CATEGORY_INFRASTRUCTURE
    } else {
        CATEGORY_CODE
    }
}

pub fn failure_category(record: &Map<String, Value>) -> Option<&'static str> {
    match normalized_status(record).as_str() {
        Some(SESSION_LOST_STATUS) => Some(CATEGORY_INFRASTRUCTURE),
        Some("failed") => Some(CATEGORY_CODE),
        _ => None,
    }
}

pub fn render_experiment(record: &Map<String, Value>) -> String {
    let status = normalized_status(record);
    let mut header = format!("[{EXPERIMENT_KIND}] fornax");
    if truthy(&status) {
        header.push_str(&format!(" ({})", py_str(&status)));
    }
    let title = first_text(record, &TITLE_KEYS);
    if !title.is_empty() {
        header.push_str(&format!(": {title}"));
    }
    let mut lines = vec![header];
    if let Some(category) = failure_category(record) {
        lines.push(format!("Failure category: {category}"));
    }
    let mut shown: Vec<&str> = TITLE_KEYS.to_vec();
    shown.push("failure_category");
    for (key, label) in DETAIL_KEYS {
        let value = get(record, key);
        shown.push(key);
        if truthy(value) {
            lines.push(format!("{label}: {}", stringify_compact(value, 600, true)));
        }
    }
    let rest: Map<String, Value> = record
        .iter()
        .filter(|(key, value)| !shown.contains(&key.as_str()) && truthy(value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if !rest.is_empty() {
        lines.push(format!("Details: {}", stringify_compact(&Value::Object(rest), 800, true)));
    }
    lines.join("\n")
}

fn experiment_meta(record: &Map<String, Value>) -> ChunkMeta {
    let created = first_text(record, &TIME_KEYS);
    let updated = first_text(record, &["finished_at", "updated_at", "ended_at"]);
    let files: Vec<String> = get(record, "files")
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).take(20).collect())
        .unwrap_or_default();
    let thread_id = get(record, "thread_id");
    ChunkMeta {
        thread_id: if truthy(thread_id) { json!(py_str(thread_id)) } else { Value::Null },
        project_title: json!(first_text(record, &["project", "project_title", "project_id"])),
        workspace_root: json!(first_text(record, &["workspace_root", "cwd"])),
        provider: json!("colab"),
        model: json!(first_text(record, &["gpu", "accelerator", "model"])),
        tool_name: json!("fornax"),
        status: normalized_status(record),
        file_paths: files,
        created_at: if created.is_empty() { Value::Null } else { json!(created) },
        updated_at: if updated.is_empty() {
            if created.is_empty() { Value::Null } else { json!(created) }
        } else {
            json!(updated)
        },
        ..Default::default()
    }
}

fn record_id(record: &Map<String, Value>, rel: &str, line: usize) -> String {
    let keys = if get(record, "schema").as_i64() >= Some(CARD_SCHEMA_WITH_JOB_IDS) { &ID_KEYS_SCHEMA_2 } else { &ID_KEYS };
    let found = first_text(record, keys);
    if found.is_empty() {
        format!("{rel}:{line}")
    } else {
        found
    }
}

pub fn index_experiments(root: &Path, cat: &Connection, now_iso: &str) -> Result<ExperimentStats> {
    let mut stats = ExperimentStats { records: 0, upserted: 0, unchanged: 0 };
    let base = experiments_dir(root);
    for path in candidate_files(root) {
        let rel = path.strip_prefix(&base).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        let size = std::fs::metadata(&path).map(|m| m.len() as i64).unwrap_or(0);
        let previous: Option<(i64, i64)> = cat
            .query_row("select size, lines_done from experiment_files where relpath=?", [&rel], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let skip_lines = match previous {
            Some((old_size, _)) if old_size == size => continue,
            Some((old_size, done)) if size > old_size => done as usize,
            _ => 0,
        };
        let content = std::fs::read(&path)?;
        let text = String::from_utf8_lossy(&content);
        let mut lines: Vec<&str> = text.lines().collect();
        if !text.ends_with('\n') {
            lines.pop();
        }
        let line_count = lines.len();
        for (index, raw_line) in lines.into_iter().enumerate() {
            if index < skip_lines {
                continue;
            }
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(Value::Object(record)) = pyjson::parse(trimmed) else { continue };
            let id = record_id(&record, &rel, index + 1);
            let mut meta = experiment_meta(&record);
            meta.item_id = json!(id);
            let title = first_text(&record, &TITLE_KEYS);
            let (up, un) = sync_entity_chunks(
                cat,
                &format!("fornax:experiment:{id}"),
                &format!("fornax:exp:{id}"),
                EXPERIMENT_KIND,
                &title,
                &render_experiment(&record),
                &meta,
                now_iso,
            )?;
            stats.records += 1;
            stats.upserted += up;
            stats.unchanged += un;
        }
        cat.execute(
            "insert or replace into experiment_files values(?,?,?,?)",
            params![rel, size, line_count as i64, now_iso],
        )?;
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_failed_experiment_with_diagnosis() {
        let record = pyjson::parse(
            r#"{"id":"exp-1","project":"Demo","status":"CRASHED","gpu":"L4","error":"CUDA out of memory","diagnosis":"batch too large","hint":"halve batch size"}"#,
        )
        .and_then(|v| v.as_object().cloned())
        .unwrap();
        let text = render_experiment(&record);
        assert!(text.starts_with("[colab_experiment] fornax (failed)"));
        assert!(text.contains("Diagnosis: batch too large"));
        assert!(text.contains("Hint: halve batch size"));
        assert_eq!(normalized_status(&record), json!("failed"));
    }
}
