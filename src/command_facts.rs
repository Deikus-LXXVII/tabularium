use crate::pyjson;
use crate::redact::redact_secrets;
use crate::text::{char_len, char_slice};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

pub const OUTPUT_PREVIEW_CHARS: usize = 1200;
pub const OUTPUT_TAIL_CHARS: usize = 2000;

pub const FACT_COLUMNS: [&str; 4] = ["exit_code", "exit_conflict", "output_tail", "output_tail_whole"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadExit {
    Code(i64),
    Conflicting,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputTail {
    pub text: String,
    pub whole: bool,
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
}

impl CommandFacts {
    pub const NONE: CommandFacts = CommandFacts { exit: None, tail: None };

    pub fn is_none(&self) -> bool {
        self.exit.is_none() && self.tail.is_none()
    }

    pub fn from_payload(payload: &Map<String, Value>) -> Self {
        CommandFacts { exit: payload_exit(payload), tail: output_tail(payload.get("output").unwrap_or(&Value::Null)) }
    }

    pub fn from_values(exit_code: Option<i64>, exit_conflict: Option<i64>, output_tail: Option<String>, output_tail_whole: Option<i64>) -> Self {
        let exit = match (exit_conflict, exit_code) {
            (Some(flag), _) if flag != 0 => Some(PayloadExit::Conflicting),
            (_, Some(code)) => Some(PayloadExit::Code(code)),
            _ => None,
        };
        let tail = output_tail.map(|text| OutputTail { text, whole: output_tail_whole == Some(1) });
        CommandFacts { exit, tail }
    }

    pub fn from_json(record: &Map<String, Value>) -> Self {
        let integer = |key: &str| match record.get(key) {
            Some(Value::Bool(flag)) => Some(i64::from(*flag)),
            Some(other) => other.as_i64(),
            None => None,
        };
        let tail = record.get("output_tail").and_then(Value::as_str).map(str::to_string);
        Self::from_values(integer("exit_code"), integer("exit_conflict"), tail, integer("output_tail_whole"))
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

fn output_tail(output: &Value) -> Option<OutputTail> {
    let text = match output {
        Value::Null => return None,
        Value::String(text) => text.clone(),
        other => pyjson::compact(other),
    };
    if char_len(&text) <= OUTPUT_PREVIEW_CHARS {
        return None;
    }
    let redacted = redact_secrets(&text);
    let total = char_len(&redacted);
    if total <= OUTPUT_TAIL_CHARS {
        return Some(OutputTail { text: redacted, whole: true });
    }
    let cut = total - OUTPUT_TAIL_CHARS;
    let window = char_slice(&redacted, cut, total);
    let starts_on_line = char_slice(&redacted, cut - 1, cut) == "\n";
    let tail = if starts_on_line { window } else { &window[window.find('\n')? + 1..] };
    (!tail.trim().is_empty()).then(|| OutputTail { text: tail.to_string(), whole: false })
}
