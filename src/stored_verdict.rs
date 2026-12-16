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
    }
}

fn unproven_of(code: &str, status: &str) -> Option<Unproven> {
    Some(match code {
        "status_not_completed" => Unproven::StatusNotCompleted(status.to_string()),
        "unsupported_shape" => Unproven::UnsupportedShape,
        "truncated" => Unproven::Truncated,
        "missing_summary" => Unproven::MissingSummary,
        "conflicting_exit" => Unproven::ConflictingExit,
        _ => return None,
    })
}

fn integer_of(value: ValueRef) -> Option<i64> {
    match value {
        ValueRef::Integer(number) => Some(number),
        _ => None,
    }
}

fn text_of(value: ValueRef) -> Option<String> {
    match value {
        ValueRef::Text(text) => std::str::from_utf8(text).ok().map(str::to_string),
        _ => None,
    }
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
        Ok(StoredVerdict {
            oracle_rules: integer_of(at(0)?),
            check_verdict: text_of(at(1)?),
            check_normalized: text_of(at(2)?),
            check_working_dirs: text_of(at(3)?),
            follow_up_inert: integer_of(at(4)?),
            exit_code: integer_of(at(5)?),
        })
    }

    pub fn from_json(record: &Map<String, Value>) -> Self {
        let integer = |key: &str| match record.get(key) {
            Some(Value::Number(number)) => number.as_i64(),
            _ => None,
        };
        let text = |key: &str| record.get(key).and_then(Value::as_str).map(str::to_string);
        StoredVerdict {
            oracle_rules: integer("oracle_rules"),
            check_verdict: text("check_verdict"),
            check_normalized: text("check_normalized"),
            check_working_dirs: text("check_working_dirs"),
            follow_up_inert: integer("follow_up_inert"),
            exit_code: integer("exit_code"),
        }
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
        let inert_follow_up = match self.follow_up_inert? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let identity = self.identity()?;
        let check = match self.check_verdict.as_deref()? {
            NOT_A_CHECK => CheckRun::NotACheck,
            FAILED => CheckRun::Failed,
            PASSED => {
                let CheckIdentity { normalized, scope } = identity.clone()?;
                CheckRun::Passed { normalized, scope }
            }
            other => CheckRun::Unproven(unproven_of(other.strip_prefix(UNPROVEN_PREFIX)?, status)?),
        };
        Some(RunJudgment { check, identity, inert_follow_up })
    }
}

pub fn judge_chunk(chunk_text: &str, status: &str, workspace_root: &str, stored: &StoredVerdict) -> RunJudgment {
    stored.current_judgment(status).unwrap_or_else(|| check_evidence::judge_chunk_text(chunk_text, status, workspace_root))
}
