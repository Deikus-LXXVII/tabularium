use crate::check_evidence::scan_output_signals;
use crate::db;
use crate::pyjson;
use crate::redact::redact_secrets;
use crate::text::{char_len, char_slice};
use anyhow::Result;
use rusqlite::{Connection, Row};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

pub const OUTPUT_PREVIEW_CHARS: usize = 1200;
pub const OUTPUT_TAIL_CHARS: usize = 2000;

pub const FACT_COLUMNS: [&str; 5] = ["exit_code", "exit_conflict", "output_tail", "output_tail_whole", "output_signals"];

const FACT_COLUMN_TYPES: [&str; 5] = ["int", "int", "text", "int", "int"];

pub fn ensure_fact_columns(con: &Connection, table: &str) -> Result<()> {
    let columns: Vec<(&str, &str)> = FACT_COLUMNS.iter().copied().zip(FACT_COLUMN_TYPES).collect();
    db::ensure_columns(con, table, &columns)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputSignals(u8);

impl OutputSignals {
    pub const TRUNCATION: OutputSignals = OutputSignals(1);
    pub const WARNING: OutputSignals = OutputSignals(2);
    pub const HARD_FAILURE: OutputSignals = OutputSignals(4);
    pub const FAILURE_MARKER: OutputSignals = OutputSignals(8);
    pub const PYTEST_ERROR: OutputSignals = OutputSignals(16);
    pub const ZERO_FILES: OutputSignals = OutputSignals(32);
    const KNOWN_BITS: u8 = 63;

    pub fn bits(self) -> i64 {
        i64::from(self.0)
    }

    pub fn from_bits(bits: i64) -> Option<Self> {
        u8::try_from(bits).ok().filter(|byte| byte & !Self::KNOWN_BITS == 0).map(OutputSignals)
    }

    pub fn contains(self, other: OutputSignals) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn with(self, other: OutputSignals) -> Self {
        OutputSignals(self.0 | other.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadExit {
    Code(i64),
    Conflicting,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputTail {
    pub text: String,
    pub whole: bool,
    pub signals: Option<OutputSignals>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandFacts {
    pub exit: Option<PayloadExit>,
    pub tail: Option<OutputTail>,
}

pub struct FactValues<'a> {
    pub exit_code: Option<i64>,
    pub exit_conflict: Option<i64>,
    pub output_tail: Option<&'a str>,
    pub output_tail_whole: Option<i64>,
    pub output_signals: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartFacts {
    pub single: CommandFacts,
    pub split: CommandFacts,
}

impl PartFacts {
    pub fn from_payload(payload: &Map<String, Value>) -> Self {
        let exit = payload_exit(payload);
        let (above_preview, any_length) = output_tails(payload.get("output").unwrap_or(&Value::Null));
        PartFacts { single: CommandFacts { exit, tail: above_preview }, split: CommandFacts { exit, tail: any_length } }
    }

    pub fn for_parts(&self, part_count: usize) -> &CommandFacts {
        if part_count > 1 {
            &self.split
        } else {
            &self.single
        }
    }
}

impl CommandFacts {
    pub const NONE: CommandFacts = CommandFacts { exit: None, tail: None };

    pub fn is_none(&self) -> bool {
        self.exit.is_none() && self.tail.is_none()
    }

    pub fn from_payload(payload: &Map<String, Value>) -> Self {
        PartFacts::from_payload(payload).single
    }

    pub fn from_row(row: &Row, first_column: usize) -> rusqlite::Result<Self> {
        Ok(Self::from_values(
            row.get(first_column)?,
            row.get(first_column + 1)?,
            row.get(first_column + 2)?,
            row.get(first_column + 3)?,
            row.get(first_column + 4)?,
        ))
    }

    pub fn from_values(
        exit_code: Option<i64>,
        exit_conflict: Option<i64>,
        output_tail: Option<String>,
        output_tail_whole: Option<i64>,
        output_signals: Option<i64>,
    ) -> Self {
        let exit = match (exit_conflict, exit_code) {
            (Some(flag), _) if flag != 0 => Some(PayloadExit::Conflicting),
            (_, Some(code)) => Some(PayloadExit::Code(code)),
            _ => None,
        };
        let tail = output_tail.map(|text| OutputTail {
            text,
            whole: output_tail_whole == Some(1),
            signals: output_signals.and_then(OutputSignals::from_bits),
        });
        CommandFacts { exit, tail }
    }

    pub fn from_json(record: &Map<String, Value>) -> Self {
        let integer = |key: &str| match record.get(key) {
            Some(Value::Bool(flag)) => Some(i64::from(*flag)),
            Some(other) => other.as_i64(),
            None => None,
        };
        let tail = record.get("output_tail").and_then(Value::as_str).map(str::to_string);
        Self::from_values(integer("exit_code"), integer("exit_conflict"), tail, integer("output_tail_whole"), integer("output_signals"))
    }

    pub fn values(&self) -> FactValues<'_> {
        FactValues {
            exit_code: match self.exit {
                Some(PayloadExit::Code(code)) => Some(code),
                _ => None,
            },
            exit_conflict: matches!(self.exit, Some(PayloadExit::Conflicting)).then_some(1),
            output_tail: self.tail.as_ref().map(|tail| tail.text.as_str()),
            output_tail_whole: self.tail.as_ref().map(|tail| i64::from(tail.whole)),
            output_signals: self.tail.as_ref().and_then(|tail| tail.signals).map(OutputSignals::bits),
        }
    }
}

fn payload_exit(payload: &Map<String, Value>) -> Option<PayloadExit> {
    let item = payload.get("item").and_then(Value::as_object);
    let mut codes = BTreeSet::new();
    let mut unreadable = false;
    for container in std::iter::once(payload).chain(item) {
        for key in ["exitCode", "exit_code"] {
            match container.get(key) {
                None | Some(Value::Null) => {}
                Some(value) => match value.as_i64() {
                    Some(code) => {
                        codes.insert(code);
                    }
                    None => unreadable = true,
                },
            }
        }
    }
    if unreadable {
        return Some(PayloadExit::Conflicting);
    }
    let mut distinct = codes.into_iter();
    match (distinct.next(), distinct.next()) {
        (None, _) => None,
        (Some(code), None) => Some(PayloadExit::Code(code)),
        (Some(_), Some(_)) => Some(PayloadExit::Conflicting),
    }
}

fn output_tails(output: &Value) -> (Option<OutputTail>, Option<OutputTail>) {
    let text = match output {
        Value::Null => return (None, None),
        Value::String(text) => text.clone(),
        other => pyjson::compact(other),
    };
    let longer_than_preview = char_len(&text) > OUTPUT_PREVIEW_CHARS;
    if !longer_than_preview && text.trim().is_empty() {
        return (None, None);
    }
    let tail = build_tail(&text);
    (if longer_than_preview { tail.clone() } else { None }, tail)
}

fn build_tail(text: &str) -> Option<OutputTail> {
    let redacted = redact_secrets(text);
    let signals = Some(scan_output_signals(&redacted));
    let total = char_len(&redacted);
    if total <= OUTPUT_TAIL_CHARS {
        return Some(OutputTail { text: redacted, whole: true, signals });
    }
    let cut = total - OUTPUT_TAIL_CHARS;
    let window = char_slice(&redacted, cut, total);
    let starts_on_line = char_slice(&redacted, cut - 1, cut) == "\n";
    let tail = if starts_on_line { window } else { &window[window.find('\n')? + 1..] };
    (!tail.trim().is_empty()).then(|| OutputTail { text: tail.to_string(), whole: false, signals })
}
