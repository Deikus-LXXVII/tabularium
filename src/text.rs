pub fn py_isspace(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

pub fn py_strip(text: &str) -> &str {
    text.trim_matches(py_isspace)
}

pub fn char_len(text: &str) -> usize {
    text.chars().count()
}

pub fn char_prefix(text: &str, count: usize) -> &str {
    match text.char_indices().nth(count) {
        Some((byte_index, _)) => &text[..byte_index],
        None => text,
    }
}

pub fn char_slice(text: &str, start: usize, end: usize) -> &str {
    let begin = byte_offset(text, start);
    let finish = byte_offset(text, end.max(start));
    &text[begin..finish]
}

pub fn byte_offset(text: &str, chars: usize) -> usize {
    text.char_indices().nth(chars).map(|(index, _)| index).unwrap_or(text.len())
}

pub fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for ch in text.chars() {
        if py_isspace(ch) {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    out
}

pub fn compact_snippet(text: &str, limit: usize) -> String {
    let cleaned = collapse_whitespace(py_strip(text));
    if char_len(&cleaned) <= limit {
        return cleaned;
    }
    let head = char_prefix(&cleaned, limit).trim_end_matches(py_isspace);
    format!("{head}...")
}

pub fn trim_ellipsis(text: &str, limit: usize) -> String {
    let stripped = py_strip(text);
    if char_len(stripped) <= limit {
        return stripped.to_string();
    }
    let head = char_prefix(stripped, limit).trim_end_matches(py_isspace);
    format!("{head}\u{2026}")
}

pub fn split_once_after<'a>(text: &'a str, marker: &str, terminator: &str) -> &'a str {
    match text.split_once(marker) {
        Some((_, rest)) => rest.split_once(terminator).map(|(head, _)| head).unwrap_or(rest),
        None => "",
    }
}

pub fn rfind_chars(chars: &[char], needle: &[char], start: usize, end: usize) -> Option<usize> {
    if needle.is_empty() || end > chars.len() || start >= end || end - start < needle.len() {
        return None;
    }
    let last = end - needle.len();
    (start..=last).rev().find(|&index| chars[index..index + needle.len()] == *needle)
}
