#![forbid(unsafe_code)]
//! YAML-LD / TOON flow 集合、标量编码与词法扫描辅助（从 `yaml_ld.rs` 拆分，保持单文件 <= 450 行）。

use crate::error::RdfError;

pub(super) const MAX_NESTING_DEPTH: usize = 64;

pub(super) fn parse_err(line: usize, col: usize, msg: impl Into<String>) -> RdfError {
    RdfError::Parse {
        line,
        col,
        kind: format!("yaml-ld: {}", msg.into()),
    }
}

pub(super) fn is_seq_marker(s: &str) -> bool {
    s == "-" || s.starts_with("- ")
}

pub(super) fn strip_inline_comment(s: &str) -> Result<&str, RdfError> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = s.as_bytes();
    for (i, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' if i == 0 || bytes[i - 1] == b' ' => return Ok(s[..i].trim_end()),
                _ => {}
            }
        }
    }
    Ok(s)
}

pub(super) fn find_mapping_colon(s: &str) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut flow_depth = 0usize;
    let bytes = s.as_bytes();
    for (i, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '{' | '[' => flow_depth += 1,
                '}' | ']' => flow_depth = flow_depth.saturating_sub(1),
                ':' if flow_depth == 0 => {
                    let next = bytes.get(i + 1).copied();
                    if next.is_none() || matches!(next, Some(b' ')) {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

pub(super) fn flow_balance(s: &str) -> i32 {
    let mut bal = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
        } else if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '{' | '[' => bal += 1,
                '}' | ']' => bal -= 1,
                _ => {}
            }
        }
    }
    bal
}

pub(super) fn parse_flow_value(raw: &str, row: usize, depth: usize) -> Result<String, RdfError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(parse_err(
            row,
            1,
            format!("nesting depth exceeds limit {MAX_NESTING_DEPTH}"),
        ));
    }
    let s = raw.trim();
    if s.starts_with('{') && s.ends_with('}') {
        let inner = s[1..s.len() - 1].trim();
        if inner.is_empty() {
            return Ok("{}".to_string());
        }
        let mut out = Vec::new();
        for part in split_flow_items(inner, row)? {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            let Some(colon) = find_flow_colon(p) else {
                return Err(parse_err(
                    row,
                    1,
                    format!("invalid flow mapping entry: {p}"),
                ));
            };
            let k_raw = p[..colon].trim();
            if k_raw == "<<" {
                return Err(parse_err(row, 1, "YAML merge key '<<' is forbidden"));
            }
            reject_forbidden_prefix(k_raw, row)?;
            let k = decode_key(k_raw, row)?;
            let v_raw = p[colon + 1..].trim();
            let v = if v_raw.starts_with('{') || v_raw.starts_with('[') {
                parse_flow_value(v_raw, row, depth + 1)?
            } else {
                encode_scalar(v_raw, row)?
            };
            out.push(format!("{}:{}", json_quote_str(&k), v));
        }
        Ok(format!("{{{}}}", out.join(",")))
    } else if s.starts_with('[') && s.ends_with(']') {
        let inner = s[1..s.len() - 1].trim();
        if inner.is_empty() {
            return Ok("[]".to_string());
        }
        let mut out = Vec::new();
        for part in split_flow_items(inner, row)? {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            if p.starts_with('{') || p.starts_with('[') {
                out.push(parse_flow_value(p, row, depth + 1)?);
            } else {
                out.push(encode_scalar(p, row)?);
            }
        }
        Ok(format!("[{}]", out.join(",")))
    } else {
        encode_scalar(s, row)
    }
}

fn split_flow_items(s: &str, row: usize) -> Result<Vec<&str>, RdfError> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (i, ch) in s.char_indices() {
        if escaped {
            escaped = false;
        } else if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '{' | '[' => depth += 1,
                '}' | ']' => {
                    if depth == 0 {
                        return Err(parse_err(row, i + 1, "unmatched closing flow delimiter"));
                    }
                    depth -= 1;
                }
                ',' if depth == 0 => {
                    parts.push(&s[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
    }
    if in_single || in_double || depth != 0 {
        return Err(parse_err(row, 1, "unterminated quote or flow delimiter"));
    }
    parts.push(&s[start..]);
    Ok(parts)
}

fn find_flow_colon(s: &str) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut depth = 0usize;
    let bytes = s.as_bytes();
    for (i, ch) in s.char_indices() {
        if escaped {
            escaped = false;
        } else if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '{' | '[' => depth += 1,
                '}' | ']' => depth = depth.saturating_sub(1),
                ':' if depth == 0 => {
                    let next = bytes.get(i + 1).copied();
                    if next.is_none() || matches!(next, Some(b' ' | b',' | b'}' | b']')) {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
    }
    None
}

pub(super) fn reject_forbidden_prefix(token: &str, row: usize) -> Result<(), RdfError> {
    if token.starts_with('&') || token.starts_with('*') {
        return Err(parse_err(
            row,
            1,
            "YAML anchor '&' / alias '*' is forbidden",
        ));
    }
    if token.starts_with('!') {
        return Err(parse_err(
            row,
            1,
            "explicit YAML '!' / '!!' tag is forbidden",
        ));
    }
    Ok(())
}

pub(super) fn decode_key(raw: &str, row: usize) -> Result<String, RdfError> {
    if raw.starts_with('"') {
        serde_json::from_str::<String>(raw)
            .map_err(|e| parse_err(row, 1, format!("invalid quoted key: {e}")))
    } else if raw.starts_with('\'') && raw.ends_with('\'') && raw.len() >= 2 {
        Ok(raw[1..raw.len() - 1].replace("''", "'"))
    } else {
        Ok(raw.to_string())
    }
}

pub(super) fn encode_scalar(raw: &str, row: usize) -> Result<String, RdfError> {
    let s = raw.trim();
    if s.is_empty() || s == "null" || s == "~" {
        return Ok("null".to_string());
    }
    reject_forbidden_prefix(s, row)?;
    if s.starts_with('"') {
        let decoded: String = serde_json::from_str(s)
            .map_err(|e| parse_err(row, 1, format!("invalid double-quoted string: {e}")))?;
        return Ok(json_quote_str(&decoded));
    }
    if s.starts_with('\'') {
        if !s.ends_with('\'') || s.len() < 2 {
            return Err(parse_err(row, 1, "unterminated single-quoted string"));
        }
        let decoded = s[1..s.len() - 1].replace("''", "'");
        return Ok(json_quote_str(&decoded));
    }
    if s == "true" || s == "false" {
        return Ok(s.to_string());
    }
    if is_json_number_lexical(s) {
        return Ok(s.to_string());
    }
    Ok(json_quote_str(s))
}

fn is_json_number_lexical(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0usize;
    if bytes[i] == b'-' {
        i += 1;
        if i >= bytes.len() {
            return false;
        }
    }
    if bytes[i] == b'0' {
        i += 1;
        if i < bytes.len() && bytes[i].is_ascii_digit() {
            return false;
        }
    } else if bytes[i].is_ascii_digit() {
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    } else {
        return false;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == frac_start {
            return false;
        }
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

pub(super) fn json_quote_str(s: &str) -> String {
    serde_json::to_string(s).expect("string serialization to JSON cannot fail")
}
