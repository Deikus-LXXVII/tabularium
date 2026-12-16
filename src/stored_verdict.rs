use crate::check_evidence::{self, CheckIdentity, CheckRun, CheckScope, PayloadExit, RunJudgment, Unproven, ORACLE_RULES_VERSION};
use crate::db;
use anyhow::Result;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row};
use serde_json::{json, Map, Value};

pub const VERDICT_COLUMNS: [&str; 6] = ["oracle_rules", "check_verdict", "check_normalized", "check_working_dirs", "follow_up_inert", "exit_code"];

const VERDICT_COLUMN_TYPES: [&str; 6] = ["int", "text", "text", "text", "int", "int"];

pub fn ensure_verdict_columns(con: &Connection, table: &str) -> Result<()> {
    let columns: Vec<(&str, &str)> = VERDICT_COLUMNS.iter().copied().zip(VERDICT_COLUMN_TYPES).collect();
    db::ensure_columns(con, table, &columns)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredVerdict {
    pub oracle_rules: Option<i64>,
    pub check_verdict: Option<String>,
    pub check_normalized: Option<String>,
    pub check_working_dirs: Option<String>,
    pub follow_up_inert: Option<i64>,
    pub exit_code: Option<i64>,
}

const PASSED: &str = "passed";
const FAILED: &str = "failed";
const NOT_A_CHECK: &str = "not_a_check";
const UNPROVEN_PREFIX: &str = "unproven:";

fn unproven_code(reason: &Unproven) -> &'static str {
    match reason {
        Unproven::StatusNotCompleted(_) => "status_not_completed",
        Unproven::UnsupportedShape => "unsupported_shape",
        Unproven::Truncated => "truncated",
        Unproven::MissingSummary => "missing_summary",
        Unproven::ConflictingExit => "conflicting_exit",
        Unproven::Redacted => "redacted",
    }
}

fn unproven_of(code: &str, status: &str) -> Option<Unproven> {
    Some(match code {
        "status_not_completed" => Unproven::StatusNotCompleted(status.to_string()),
        "unsupported_shape" => Unproven::UnsupportedShape,
        "truncated" => Unproven::Truncated,
        "missing_summary" => Unproven::MissingSummary,
        "conflicting_exit" => Unproven::ConflictingExit,
        "redacted" => Unproven::Redacted,
        _ => return None,
    })
}

fn column_integer(value: ValueRef) -> Option<Option<i64>> {
    match value {
        ValueRef::Null => Some(None),
        ValueRef::Integer(number) => Some(Some(number)),
        _ => None,
    }
}

fn column_text(value: ValueRef) -> Option<Option<String>> {
    match value {
        ValueRef::Null => Some(None),
        ValueRef::Text(text) => std::str::from_utf8(text).ok().map(|text| Some(text.to_string())),
        _ => None,
    }
}

fn json_integer(record: &Map<String, Value>, key: &str) -> Option<Option<i64>> {
    match record.get(key) {
        None => Some(None),
        Some(Value::Number(number)) => number.as_i64().map(Some),
        Some(_) => None,
    }
}

fn json_text(record: &Map<String, Value>, key: &str) -> Option<Option<String>> {
    match record.get(key) {
        None => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(_) => None,
    }
}

fn is_one_named_directory(working_dirs: &[String]) -> bool {
    matches!(working_dirs, [directory] if !directory.trim().is_empty())
}

impl StoredVerdict {
    pub const NONE: StoredVerdict = StoredVerdict {
        oracle_rules: None,
        check_verdict: None,
        check_normalized: None,
        check_working_dirs: None,
        follow_up_inert: None,
        exit_code: None,
    };

    pub fn of(judgment: &RunJudgment, payload_exit: Option<PayloadExit>) -> Self {
        let check_verdict = match &judgment.check {
            CheckRun::NotACheck => NOT_A_CHECK.to_string(),
            CheckRun::Passed { .. } => PASSED.to_string(),
            CheckRun::Failed => FAILED.to_string(),
            CheckRun::Unproven(reason) => format!("{UNPROVEN_PREFIX}{}", unproven_code(reason)),
        };
        StoredVerdict {
            oracle_rules: Some(ORACLE_RULES_VERSION),
            check_verdict: Some(check_verdict),
            check_normalized: judgment.identity.as_ref().map(|identity| identity.normalized.clone()),
            check_working_dirs: judgment.identity.as_ref().map(|identity| json!(identity.scope.working_dirs).to_string()),
            follow_up_inert: Some(i64::from(judgment.inert_follow_up)),
            exit_code: match payload_exit {
                Some(PayloadExit::Code(code)) => Some(code),
                _ => None,
            },
        }
    }

    pub fn from_row(row: &Row, first_column: usize) -> rusqlite::Result<Self> {
        let at = |offset: usize| row.get_ref(first_column + offset);
        let values = [at(0)?, at(1)?, at(2)?, at(3)?, at(4)?, at(5)?];
        let read = || {
            Some(StoredVerdict {
                oracle_rules: column_integer(values[0])?,
                check_verdict: column_text(values[1])?,
                check_normalized: column_text(values[2])?,
                check_working_dirs: column_text(values[3])?,
                follow_up_inert: column_integer(values[4])?,
                exit_code: column_integer(values[5])?,
            })
        };
        Ok(read().unwrap_or(Self::NONE))
    }

    pub fn from_json(record: &Map<String, Value>) -> Self {
        let read = || {
            Some(StoredVerdict {
                oracle_rules: json_integer(record, "oracle_rules")?,
                check_verdict: json_text(record, "check_verdict")?,
                check_normalized: json_text(record, "check_normalized")?,
                check_working_dirs: json_text(record, "check_working_dirs")?,
                follow_up_inert: json_integer(record, "follow_up_inert")?,
                exit_code: json_integer(record, "exit_code")?,
            })
        };
        read().unwrap_or(Self::NONE)
    }

    pub fn insert_into_json(&self, record: &mut Map<String, Value>) {
        let integers = [("oracle_rules", self.oracle_rules), ("follow_up_inert", self.follow_up_inert), ("exit_code", self.exit_code)];
        for (key, value) in integers {
            if let Some(number) = value {
                record.insert(key.to_string(), json!(number));
            }
        }
        let texts = [
            ("check_verdict", &self.check_verdict),
            ("check_normalized", &self.check_normalized),
            ("check_working_dirs", &self.check_working_dirs),
        ];
        for (key, value) in texts {
            if let Some(text) = value {
                record.insert(key.to_string(), json!(text));
            }
        }
    }

    fn identity(&self) -> Option<Option<CheckIdentity>> {
        match (&self.check_normalized, &self.check_working_dirs) {
            (None, None) => Some(None),
            (Some(normalized), Some(working_dirs)) => {
                let working_dirs: Vec<String> = serde_json::from_str(working_dirs).ok()?;
                Some(Some(CheckIdentity { normalized: normalized.clone(), scope: CheckScope { working_dirs } }))
            }
            _ => None,
        }
    }

    pub fn current_judgment(&self, status: &str) -> Option<RunJudgment> {
        if self.oracle_rules != Some(ORACLE_RULES_VERSION) {
            return None;
        }
        let identity = self.identity().flatten();
        Some(self.well_formed_judgment(status).unwrap_or_else(|| self.failing_closed(identity, status)))
    }

    fn well_formed_judgment(&self, status: &str) -> Option<RunJudgment> {
        let inert_follow_up = match self.follow_up_inert? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let identity = self.identity()?;
        let check = match self.check_verdict.as_deref()? {
            NOT_A_CHECK => CheckRun::NotACheck,
            FAILED => CheckRun::Failed,
            PASSED => match identity.clone() {
                Some(CheckIdentity { normalized, scope }) if !normalized.trim().is_empty() && is_one_named_directory(&scope.working_dirs) => {
                    CheckRun::Passed { normalized, scope }
                }
                _ => return None,
            },
            other => CheckRun::Unproven(unproven_of(other.strip_prefix(UNPROVEN_PREFIX)?, status)?),
        };
        let claims_success = inert_follow_up || matches!(check, CheckRun::Passed { .. });
        let consistent = (self.run_succeeded(status) || !claims_success) && verdict_fits_its_run(&check, identity.is_some(), inert_follow_up, status);
        consistent.then_some(RunJudgment { check, identity, inert_follow_up })
    }

    fn run_succeeded(&self, status: &str) -> bool {
        status == "completed" && matches!(self.exit_code, None | Some(0))
    }

    fn failing_closed(&self, identity: Option<CheckIdentity>, status: &str) -> RunJudgment {
        let known_failure = status == "failed" || self.exit_code.is_some_and(|code| code != 0) || self.check_verdict.as_deref() == Some(FAILED);
        let check = if known_failure { CheckRun::Failed } else { CheckRun::Unproven(Unproven::MissingSummary) };
        RunJudgment { check, identity, inert_follow_up: false }
    }
}

fn verdict_fits_its_run(check: &CheckRun, has_identity: bool, inert_follow_up: bool, status: &str) -> bool {
    match check {
        CheckRun::Passed { .. } | CheckRun::Failed => has_identity && !inert_follow_up,
        CheckRun::NotACheck => !has_identity,
        CheckRun::Unproven(Unproven::UnsupportedShape) => true,
        CheckRun::Unproven(Unproven::StatusNotCompleted(_)) => !inert_follow_up && !matches!(status, "completed" | "failed"),
        CheckRun::Unproven(Unproven::Truncated) => !inert_follow_up,
        CheckRun::Unproven(_) => !inert_follow_up && status != "failed",
    }
}

pub fn judge_chunk(chunk_text: &str, status: &str, workspace_root: &str, stored: &StoredVerdict) -> RunJudgment {
    stored.current_judgment(status).unwrap_or_else(|| check_evidence::judge_chunk_text(chunk_text, status, workspace_root))
}
