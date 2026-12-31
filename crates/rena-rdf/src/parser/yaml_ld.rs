#![forbid(unsafe_code)]
//! 零外部 YAML 依赖的 YAML-LD 1.2 Core JSON 子集与 TOON 解析器（`G5` / `T-01`）。
//!
//! 职责：
//! - 将 YAML-LD / TOON 文档 1:1 无损转换为标准 JSON 文本（保留精确十进制词法与 `|` / `|-`
//!   多行字面量块 `loss_ratio == 0`），直接委托 `JsonLdParser` 展开为标准 `Quad` 流；
//! - Fail-Closed 拒绝 `&anchor`、`*alias`、`<<:` 合并键、`!!tag` 自定义标签、制表符缩进及
//!   深度 `> 64` 的恶意嵌套。

use super::jsonld::{JsonLdOptions, JsonLdParser};
use super::yaml_ld_flow::{
    decode_key, encode_scalar, find_mapping_colon, flow_balance, is_seq_marker, json_quote_str,
    parse_err, parse_flow_value, reject_forbidden_prefix, strip_inline_comment, MAX_NESTING_DEPTH,
};
use super::{RdfFormat, RdfParser};
use crate::error::RdfError;
use crate::term::Quad;

/// YAML-LD 解析器（1:1 无损转 JSON-LD 1.1 AST）
pub struct YamlLdParser;

/// TOON 解析器（兼容缩进键值/数组与 YAML-LD 1.2 Core JSON 子集）
pub struct ToonParser;

impl YamlLdParser {
    pub fn parse_with_options(
        &self,
        reader: &[u8],
        opts: &JsonLdOptions,
    ) -> Result<Vec<Quad>, RdfError> {
        parse_yaml_ld_with_options(reader, opts)
    }
}

impl ToonParser {
    pub fn parse_with_options(
        &self,
        reader: &[u8],
        opts: &JsonLdOptions,
    ) -> Result<Vec<Quad>, RdfError> {
        parse_yaml_ld_with_options(reader, opts)
    }
}

fn parse_to_boxed_iter<'a>(
    reader: &'a [u8],
    base: Option<&str>,
) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
    let opts = JsonLdOptions {
        document_url: base.map(str::to_string),
        ..Default::default()
    };
    match parse_yaml_ld_with_options(reader, &opts) {
        Ok(quads) => Box::new(quads.into_iter().map(Ok)),
        Err(e) => Box::new(std::iter::once(Err(e))),
    }
}

impl RdfParser for YamlLdParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        parse_to_boxed_iter(reader, None)
    }

    fn parse_with_base<'a>(
        &self,
        reader: &'a [u8],
        base: Option<&str>,
    ) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        parse_to_boxed_iter(reader, base)
    }

    fn format(&self) -> RdfFormat {
        RdfFormat::YamlLd
    }

    fn supports_graphs(&self) -> bool {
        true
    }
}

impl RdfParser for ToonParser {
    fn parse<'a>(&self, reader: &'a [u8]) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        parse_to_boxed_iter(reader, None)
    }

    fn parse_with_base<'a>(
        &self,
        reader: &'a [u8],
        base: Option<&str>,
    ) -> Box<dyn Iterator<Item = Result<Quad, RdfError>> + 'a> {
        parse_to_boxed_iter(reader, base)
    }

    fn format(&self) -> RdfFormat {
        RdfFormat::Toon
    }

    fn supports_graphs(&self) -> bool {
        true
    }
}

const MAX_YAML_LD_BYTES: usize = 2 * 1024 * 1024;

/// 将 YAML-LD / TOON 文本无损转换为标准 JSON 文本（供调试、测试与 JSON-LD 展开）
pub fn yaml_ld_to_json(input: &str) -> Result<String, RdfError> {
    if input.len() > MAX_YAML_LD_BYTES {
        return Err(parse_err(
            1,
            1,
            format!("YAML-LD input exceeds {MAX_YAML_LD_BYTES} byte limit"),
        ));
    }
    let trimmed_top = input.trim();
    if trimmed_top.is_empty() {
        return Err(parse_err(1, 1, "empty YAML-LD document"));
    }
    // 合法紧凑 JSON（如 `{"k":"v"}`）直通 serde_json 解析并做深度 <= 64 校验
    if (trimmed_top.starts_with('{') && trimmed_top.ends_with('}'))
        || (trimmed_top.starts_with('[') && trimmed_top.ends_with(']'))
    {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed_top) {
            check_json_depth(&val, 0)?;
            return serde_json::to_string(&val)
                .map_err(|e| parse_err(1, 1, format!("json encode: {e}")));
        }
    }
    let raw_lines: Vec<String> = input
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(str::to_string)
        .collect();
    let mut parser = BlockParser {
        lines: raw_lines,
        idx: 0,
        started: false,
    };
    parser.skip_ignored()?;
    if parser.idx >= parser.lines.len() {
        return Err(parse_err(1, 1, "empty YAML-LD document"));
    }
    parser.started = true;
    let indent = parser.line_indent(parser.idx)?;
    let out = parser.parse_block(indent, 0)?;
    parser.skip_ignored()?;
    if parser.idx < parser.lines.len() {
        return Err(parse_err(
            parser.idx + 1,
            1,
            "unexpected trailing YAML-LD content or multiple documents",
        ));
    }
    Ok(out)
}

fn check_json_depth(val: &serde_json::Value, depth: usize) -> Result<(), RdfError> {
    if depth > MAX_NESTING_DEPTH {
        return Err(parse_err(
            1,
            1,
            format!("nesting depth exceeds limit {MAX_NESTING_DEPTH}"),
        ));
    }
    match val {
        serde_json::Value::Array(arr) => {
            for item in arr {
                check_json_depth(item, depth + 1)?;
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                check_json_depth(v, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn parse_yaml_ld_with_options(reader: &[u8], opts: &JsonLdOptions) -> Result<Vec<Quad>, RdfError> {
    let text = std::str::from_utf8(reader).map_err(|e| parse_err(1, 1, format!("utf8: {e}")))?;
    let json_text = yaml_ld_to_json(text)?;
    JsonLdParser.parse_with_options(json_text.as_bytes(), opts)
}

struct BlockParser {
    lines: Vec<String>,
    idx: usize,
    started: bool,
}

impl BlockParser {
    fn line_indent(&self, row: usize) -> Result<usize, RdfError> {
        let line = &self.lines[row];
        let mut spaces = 0usize;
        for (i, ch) in line.char_indices() {
            match ch {
                ' ' => spaces += 1,
                '\t' => return Err(parse_err(row + 1, i + 1, "TAB indentation is forbidden")),
                _ => break,
            }
        }
        Ok(spaces)
    }

    fn skip_ignored(&mut self) -> Result<(), RdfError> {
        while self.idx < self.lines.len() {
            let trimmed = self.lines[self.idx].trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "..." {
                self.idx += 1;
                continue;
            }
            if trimmed == "---" {
                if self.started {
                    return Err(parse_err(
                        self.idx + 1,
                        1,
                        "multi-document YAML stream ('---') is forbidden",
                    ));
                }
                self.idx += 1;
                continue;
            }
            self.line_indent(self.idx)?;
            break;
        }
        Ok(())
    }

    fn parse_block(&mut self, min_indent: usize, depth: usize) -> Result<String, RdfError> {
        if depth > MAX_NESTING_DEPTH {
            return Err(parse_err(
                self.idx + 1,
                1,
                format!("nesting depth exceeds limit {MAX_NESTING_DEPTH}"),
            ));
        }
        self.skip_ignored()?;
        if self.idx >= self.lines.len() {
            return Ok("null".to_string());
        }
        let indent = self.line_indent(self.idx)?;
        if indent < min_indent {
            return Ok("null".to_string());
        }
        let content = strip_inline_comment(self.lines[self.idx][indent..].trim_end())?;
        if is_seq_marker(content) {
            self.parse_sequence(indent, depth)
        } else if content.starts_with('{') || content.starts_with('[') {
            let row = self.idx + 1;
            let first = content.to_string();
            let joined = self.collect_flow_from(row, first)?;
            parse_flow_value(&joined, row, depth)
        } else if find_mapping_colon(content).is_some() {
            self.parse_mapping(indent, depth)
        } else {
            let row = self.idx + 1;
            self.idx += 1;
            encode_scalar(content, row)
        }
    }

    fn collect_flow_from(&mut self, row: usize, mut flow: String) -> Result<String, RdfError> {
        let mut bal = flow_balance(&flow);
        self.idx += 1;
        while bal > 0 && self.idx < self.lines.len() {
            self.line_indent(self.idx)?;
            let next = strip_inline_comment(self.lines[self.idx].trim())?;
            bal += flow_balance(next);
            flow.push(' ');
            flow.push_str(next);
            self.idx += 1;
        }
        if bal != 0 {
            return Err(parse_err(row, 1, "unterminated flow collection"));
        }
        Ok(flow)
    }

    fn parse_sequence(&mut self, seq_indent: usize, depth: usize) -> Result<String, RdfError> {
        let mut items = Vec::new();
        loop {
            self.skip_ignored()?;
            if self.idx >= self.lines.len() {
                break;
            }
            let indent = self.line_indent(self.idx)?;
            if indent < seq_indent {
                break;
            }
            if indent > seq_indent {
                return Err(parse_err(
                    self.idx + 1,
                    indent + 1,
                    "unexpected indentation in sequence",
                ));
            }
            let rest_raw = &self.lines[self.idx][indent..];
            if !is_seq_marker(rest_raw) {
                break;
            }
            let row = self.idx + 1;
            let after_dash = rest_raw[1..].trim_start_matches(' ');
            let after_indent = indent + 1 + (rest_raw.len() - 1 - after_dash.len());
            let clean = strip_inline_comment(after_dash.trim_end())?.to_string();

            if clean.is_empty() {
                self.idx += 1;
                items.push(self.parse_block(seq_indent + 1, depth + 1)?);
            } else if clean.starts_with('{') || clean.starts_with('[') {
                let flow = self.collect_flow_from(row, clean)?;
                items.push(parse_flow_value(&flow, row, depth + 1)?);
            } else if clean == "|" || clean == "|-" {
                let strip_tail = clean == "|-";
                self.idx += 1;
                let scalar = self.parse_literal_block(seq_indent, strip_tail)?;
                items.push(json_quote_str(&scalar));
            } else if find_mapping_colon(&clean).is_some() {
                items.push(self.parse_inline_seq_mapping(after_indent, &clean, depth + 1)?);
            } else {
                self.idx += 1;
                items.push(encode_scalar(&clean, row)?);
            }
        }
        Ok(format!("[{}]", items.join(",")))
    }

    fn parse_inline_seq_mapping(
        &mut self,
        map_indent: usize,
        first_pair: &str,
        depth: usize,
    ) -> Result<String, RdfError> {
        if depth > MAX_NESTING_DEPTH {
            return Err(parse_err(
                self.idx + 1,
                1,
                format!("nesting depth exceeds limit {MAX_NESTING_DEPTH}"),
            ));
        }
        let mut entries = Vec::new();
        let row = self.idx + 1;
        entries.push(self.parse_mapping_entry(row, map_indent, first_pair, depth)?);
        self.collect_mapping_entries(map_indent, depth, &mut entries)?;
        Ok(format!("{{{}}}", entries.join(",")))
    }

    fn parse_mapping(&mut self, map_indent: usize, depth: usize) -> Result<String, RdfError> {
        let mut entries = Vec::new();
        self.collect_mapping_entries(map_indent, depth, &mut entries)?;
        Ok(format!("{{{}}}", entries.join(",")))
    }

    fn collect_mapping_entries(
        &mut self,
        map_indent: usize,
        depth: usize,
        entries: &mut Vec<String>,
    ) -> Result<(), RdfError> {
        loop {
            self.skip_ignored()?;
            if self.idx >= self.lines.len() {
                break;
            }
            let indent = self.line_indent(self.idx)?;
            if indent < map_indent {
                break;
            }
            if indent > map_indent {
                return Err(parse_err(
                    self.idx + 1,
                    indent + 1,
                    "unexpected indentation in mapping",
                ));
            }
            let content =
                strip_inline_comment(self.lines[self.idx][indent..].trim_end())?.to_string();
            if is_seq_marker(&content) {
                break;
            }
            let row = self.idx + 1;
            entries.push(self.parse_mapping_entry(row, map_indent, &content, depth)?);
        }
        Ok(())
    }

    fn parse_mapping_entry(
        &mut self,
        row: usize,
        map_indent: usize,
        content: &str,
        depth: usize,
    ) -> Result<String, RdfError> {
        let Some(colon_pos) = find_mapping_colon(content) else {
            return Err(parse_err(row, 1, "expected 'key: value' mapping entry"));
        };
        let raw_key = content[..colon_pos].trim();
        if raw_key == "<<" {
            return Err(parse_err(row, 1, "YAML merge key '<<' is forbidden"));
        }
        reject_forbidden_prefix(raw_key, row)?;
        let key = decode_key(raw_key, row)?;
        let val_part = content[colon_pos + 1..].trim();

        let val_json = if val_part.is_empty() {
            self.idx += 1;
            self.skip_ignored()?;
            if self.idx >= self.lines.len() {
                "null".to_string()
            } else {
                let next_indent = self.line_indent(self.idx)?;
                let next_content =
                    strip_inline_comment(self.lines[self.idx][next_indent..].trim_end())?;
                if next_indent > map_indent
                    || (next_indent == map_indent && is_seq_marker(next_content))
                {
                    self.parse_block(next_indent, depth + 1)?
                } else {
                    "null".to_string()
                }
            }
        } else if val_part == "|" || val_part == "|-" {
            let strip_tail = val_part == "|-";
            self.idx += 1;
            let text = self.parse_literal_block(map_indent, strip_tail)?;
            json_quote_str(&text)
        } else if val_part.starts_with('{') || val_part.starts_with('[') {
            let flow = self.collect_flow_from(row, val_part.to_string())?;
            parse_flow_value(&flow, row, depth + 1)?
        } else {
            self.idx += 1;
            encode_scalar(val_part, row)?
        };

        Ok(format!("{}:{}", json_quote_str(&key), val_json))
    }

    fn parse_literal_block(
        &mut self,
        parent_indent: usize,
        strip_tail: bool,
    ) -> Result<String, RdfError> {
        let mut block_indent: Option<usize> = None;
        let mut raw_body: Vec<Option<String>> = Vec::new();
        while self.idx < self.lines.len() {
            let line = &self.lines[self.idx];
            if line.trim().is_empty() {
                raw_body.push(None);
                self.idx += 1;
                continue;
            }
            let lead_spaces = line.bytes().take_while(|b| *b == b' ').count();
            if lead_spaces <= parent_indent {
                break;
            }
            let bi = *block_indent.get_or_insert(lead_spaces);
            if lead_spaces < bi {
                break;
            }
            raw_body.push(Some(line[bi..].to_string()));
            self.idx += 1;
        }
        while matches!(raw_body.last(), Some(None)) {
            raw_body.pop();
        }
        let mut out = String::new();
        for (i, line) in raw_body.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            if let Some(s) = line {
                out.push_str(s);
            }
        }
        if !strip_tail && !out.is_empty() {
            out.push('\n');
        }
        Ok(out)
    }
}
