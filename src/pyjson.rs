use serde_json::{Map, Number, Value};
use std::fmt::Write;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Compact,
    Spaced,
    Indent(usize),
}

pub fn compact(value: &Value) -> String {
    dumps(value, Style::Compact, false)
}

pub fn spaced(value: &Value) -> String {
    dumps(value, Style::Spaced, false)
}

pub fn pretty(value: &Value) -> String {
    dumps(value, Style::Indent(2), false)
}

pub fn ascii_str(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    write_str(&mut out, text, true);
    out
}

pub fn dumps(value: &Value, style: Style, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_value(&mut out, value, style, ensure_ascii, 0);
    out
}

pub fn parse(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

fn write_value(out: &mut String, value: &Value, style: Style, ensure_ascii: bool, depth: usize) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number_repr(number)),
        Value::String(text) => write_str(out, text, ensure_ascii),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    item_separator(out, style);
                }
                newline_indent(out, style, depth + 1);
                write_value(out, item, style, ensure_ascii, depth + 1);
            }
            newline_indent(out, style, depth);
            out.push(']');
        }
        Value::Object(map) => write_object(out, map, style, ensure_ascii, depth),
    }
}

fn write_object(out: &mut String, map: &Map<String, Value>, style: Style, ensure_ascii: bool, depth: usize) {
    if map.is_empty() {
        out.push_str("{}");
        return;
    }
    out.push('{');
    for (index, (key, item)) in map.iter().enumerate() {
        if index > 0 {
            item_separator(out, style);
        }
        newline_indent(out, style, depth + 1);
        write_str(out, key, ensure_ascii);
        match style {
            Style::Compact => out.push(':'),
            _ => out.push_str(": "),
        }
        write_value(out, item, style, ensure_ascii, depth + 1);
    }
    newline_indent(out, style, depth);
    out.push('}');
}

fn item_separator(out: &mut String, style: Style) {
    match style {
        Style::Compact | Style::Indent(_) => out.push(','),
        Style::Spaced => out.push_str(", "),
    }
}

fn newline_indent(out: &mut String, style: Style, depth: usize) {
    if let Style::Indent(width) = style {
        out.push('\n');
        for _ in 0..(width * depth) {
            out.push(' ');
        }
    }
}

fn write_str(out: &mut String, text: &str, ensure_ascii: bool) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if ensure_ascii && (c as u32) > 0x7e => {
                let code = c as u32;
                if code > 0xffff {
                    let reduced = code - 0x10000;
                    let high = 0xd800 + (reduced >> 10);
                    let low = 0xdc00 + (reduced & 0x3ff);
                    let _ = write!(out, "\\u{high:04x}\\u{low:04x}");
                } else {
                    let _ = write!(out, "\\u{code:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn is_int_literal(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

pub fn number_repr(number: &Number) -> String {
    let text = number.to_string();
    if is_int_literal(&text) {
        let trimmed = text.trim_start_matches('-');
        let without_zeros = trimmed.trim_start_matches('0');
        if without_zeros.is_empty() {
            return "0".to_string();
        }
        if text.starts_with('-') {
            return format!("-{without_zeros}");
        }
        return without_zeros.to_string();
    }
    match text.parse::<f64>() {
        Ok(value) => float_repr(value),
        Err(_) => text,
    }
}

pub fn float_repr(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity".to_string() } else { "-Infinity".to_string() };
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0.0".to_string() } else { "0.0".to_string() };
    }
    let sci = format!("{:e}", value.abs());
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    let sign = if value < 0.0 { "-" } else { "" };
    if !(-4..16).contains(&exponent) {
        let mut body = digits[..1].to_string();
        if digits.len() > 1 {
            body.push('.');
            body.push_str(&digits[1..]);
        }
        let exp_sign = if exponent < 0 { '-' } else { '+' };
        return format!("{sign}{body}e{exp_sign}{:02}", exponent.abs());
    }
    if exponent >= 0 {
        let int_len = exponent as usize + 1;
        let mut padded = digits.clone();
        while padded.len() < int_len {
            padded.push('0');
        }
        let (int_part, frac_part) = padded.split_at(int_len);
        let frac = if frac_part.is_empty() { "0" } else { frac_part };
        format!("{sign}{int_part}.{frac}")
    } else {
        let zeros = "0".repeat((-exponent - 1) as usize);
        format!("{sign}0.{zeros}{digits}")
    }
}

pub fn round_to(value: f64, places: usize) -> f64 {
    format!("{value:.places$}").parse().unwrap_or(value)
}

pub fn float_value(value: f64) -> Value {
    Number::from_f64(value).map(Value::Number).unwrap_or(Value::Null)
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

pub fn or<'a>(first: &'a Value, second: &'a Value) -> &'a Value {
    if truthy(first) {
        first
    } else {
        second
    }
}

pub fn get<'a>(map: &'a Map<String, Value>, key: &str) -> &'a Value {
    map.get(key).unwrap_or(&Value::Null)
}

pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => number_repr(number),
        Value::String(text) => text.clone(),
        other => py_repr(other),
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'")),
        Value::Array(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, item)| format!("{}: {}", py_repr(&Value::String(key.clone())), py_repr(item)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => py_str(other),
    }
}

pub fn str_or_empty(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        other => py_str(other),
    }
}
