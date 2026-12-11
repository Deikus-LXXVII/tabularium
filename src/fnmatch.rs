pub fn fnmatch(name: &str, pattern: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    matches(&name, &pattern)
}

pub fn any_match(name: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| fnmatch(name, pattern))
}

fn matches(name: &[char], pattern: &[char]) -> bool {
    let mut name_index = 0;
    let mut pattern_index = 0;
    let mut star: Option<(usize, usize)> = None;
    while name_index < name.len() {
        if pattern_index < pattern.len() {
            match pattern[pattern_index] {
                '*' => {
                    star = Some((pattern_index, name_index));
                    pattern_index += 1;
                    continue;
                }
                '?' => {
                    name_index += 1;
                    pattern_index += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next)) = class_match(&pattern[pattern_index..], name[name_index]) {
                        if matched {
                            name_index += 1;
                            pattern_index += next;
                            continue;
                        }
                    } else if name[name_index] == '[' {
                        name_index += 1;
                        pattern_index += 1;
                        continue;
                    }
                }
                literal => {
                    if literal == name[name_index] {
                        name_index += 1;
                        pattern_index += 1;
                        continue;
                    }
                }
            }
        }
        match star {
            Some((star_pattern, star_name)) => {
                pattern_index = star_pattern + 1;
                name_index = star_name + 1;
                star = Some((star_pattern, star_name + 1));
            }
            None => return false,
        }
    }
    pattern[pattern_index..].iter().all(|&ch| ch == '*')
}

fn class_match(pattern: &[char], ch: char) -> Option<(bool, usize)> {
    let mut index = 1;
    let negate = index < pattern.len() && pattern[index] == '!';
    if negate {
        index += 1;
    }
    let body_start = index;
    if index < pattern.len() && pattern[index] == ']' {
        index += 1;
    }
    while index < pattern.len() && pattern[index] != ']' {
        index += 1;
    }
    if index >= pattern.len() {
        return None;
    }
    let body = &pattern[body_start..index];
    let mut found = false;
    let mut cursor = 0;
    while cursor < body.len() {
        if cursor + 2 < body.len() && body[cursor + 1] == '-' {
            if body[cursor] <= ch && ch <= body[cursor + 2] {
                found = true;
            }
            cursor += 3;
        } else {
            if body[cursor] == ch {
                found = true;
            }
            cursor += 1;
        }
    }
    Some((found != negate, index + 1))
}

#[cfg(test)]
mod tests {
    use super::fnmatch;

    #[test]
    fn globs_follow_python_fnmatch() {
        assert!(fnmatch(".env.local", ".env.*"));
        assert!(fnmatch("my-oauth.json", "*oauth*"));
        assert!(fnmatch("a.db-shm", "*.db-shm"));
        assert!(!fnmatch("session.jsonl", "*.key"));
        assert!(fnmatch("orchestration_v2_projection_threads", "orchestration_v2_projection_*"));
        assert!(fnmatch("id_rsa.pub", "id_rsa*"));
        assert!(fnmatch("x", "[!a]"));
        assert!(!fnmatch("a", "[!a]"));
        assert!(fnmatch("anything", "*"));
    }
}
