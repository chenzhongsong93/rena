//! W3C SPARQL Results JSON 序列化（接口文档 §1.1：
//! SELECT → `{"head":{"vars":[...]},"results":{"bindings":[...]}}`）
//!
//! 批 D T3：Bindings 携带 `Term`（清偿 P0 简化点①），`term_json` 按 Term 变体精确映射
//! ——NamedNode→uri / BlankNode→bnode / Literal→literal+lang+datatype，
//! 删除 P0 的词法猜类型（`is_absolute_iri` 对词法恰如 IRI 的字面量会误判）。
//!
//! 批 AF（ADR-AF2）：出口族扩至 srx/CSV/TSV——SELECT/ASK 四出口齐备，
//! srx 形态与 w3c runner `parse_srx`（批 Q1/Q1b 钉版）互为镜像；CSV 按
//! RFC 4180 引号转义（W3C SPARQL 1.1 Query Results CSV and TSV Formats），
//! TSV 用 SPARQL 词法（带引号字面量 + Turtle 转义）；triple term（RDF 1.2）
//! 在 srx 走 `<triple>` 元素、TSV 走 `<<( )>>` 形态，CSV 无规范定义取
//! TSV 词法（台账 batchAF 注记）。

use crate::algebra::{Algebra, QueryForm};
use crate::ast::{PredicatePat, SelectQuery, TermPat};
use crate::exec::Bindings;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph};
use serde_json::{json, Value};
use std::io::{self, Write};

pub fn to_json(q: &SelectQuery, rows: &[Bindings]) -> Value {
    let bindings: Vec<Value> = rows
        .iter()
        .map(|row| binding_row_json(&q.projection, row))
        .collect();
    json!({
        "head": { "vars": q.projection },
        "results": { "bindings": bindings }
    })
}

/// SELECT 结果 JSON（Algebra 管线路径，批 H T2/ADR-H2）：
/// 变量列表来自 QueryForm::Select 投影（`*` 场景 = 调用方从 AST pattern 按首次出现序
/// 收集、非 projection 直传——Algebra 路径 projection 恒 ["*"] 不裹 Project，直传会产出
/// head.vars=["*"] 的 W3C 协议错误响应，评审 I-2）；绑定项序列化复用 to_json 同一私有
/// 辅助（Term→uri/literal/bnode 映射单源，不重写）
pub fn to_select_json(vars: &[String], rows: &[Bindings]) -> Value {
    let bindings: Vec<Value> = rows.iter().map(|row| binding_row_json(vars, row)).collect();
    json!({
        "head": { "vars": vars },
        "results": { "bindings": bindings }
    })
}

/// 运行时探测 `serde_json::Map` 是否启用 `preserve_order`，保证流式美化序列化与 `serde_json::to_string_pretty(&to_select_json(...))` 逐字节一致。
fn serde_map_preserves_insertion_order() -> bool {
    static PRESERVES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PRESERVES.get_or_init(|| {
        let mut m = serde_json::Map::new();
        m.insert("b".into(), Value::Null);
        m.insert("a".into(), Value::Null);
        m.keys().next().map(String::as_str) == Some("b")
    })
}

fn write_json_str<W: Write + ?Sized>(out: &mut W, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    if bytes.iter().all(|&b| b >= 0x20 && b != b'"' && b != b'\\') {
        out.write_all(b"\"")?;
        out.write_all(bytes)?;
        out.write_all(b"\"")
    } else {
        serde_json::to_writer(out, s).map_err(io::Error::other)
    }
}

fn write_indent<W: Write + ?Sized>(out: &mut W, depth: usize) -> io::Result<()> {
    for _ in 0..depth {
        out.write_all(b"  ")?;
    }
    Ok(())
}

fn write_term_json_pretty<W: Write + ?Sized>(
    out: &mut W,
    t: &Term,
    depth: usize,
    preserve_order: bool,
) -> io::Result<()> {
    match t {
        Term::NamedNode(n) => {
            out.write_all(b"{\n")?;
            write_indent(out, depth + 1)?;
            out.write_all(b"\"type\": \"uri\",\n")?;
            write_indent(out, depth + 1)?;
            out.write_all(b"\"value\": ")?;
            write_json_str(out, &n.0)?;
            out.write_all(b"\n")?;
            write_indent(out, depth)?;
            out.write_all(b"}")
        }
        Term::BlankNode(b) => {
            out.write_all(b"{\n")?;
            write_indent(out, depth + 1)?;
            out.write_all(b"\"type\": \"bnode\",\n")?;
            write_indent(out, depth + 1)?;
            out.write_all(b"\"value\": ")?;
            write_json_str(out, b)?;
            out.write_all(b"\n")?;
            write_indent(out, depth)?;
            out.write_all(b"}")
        }
        Term::Literal(l) => {
            out.write_all(b"{\n")?;
            let mut first = true;
            let mut sep = |out: &mut W| -> io::Result<()> {
                if !first {
                    out.write_all(b",\n")?;
                }
                first = false;
                write_indent(out, depth + 1)
            };
            if preserve_order {
                sep(out)?;
                out.write_all(b"\"type\": \"literal\"")?;
                sep(out)?;
                out.write_all(b"\"value\": ")?;
                write_json_str(out, &l.lexical)?;
                if let Some(lang) = &l.lang {
                    sep(out)?;
                    out.write_all(b"\"xml:lang\": ")?;
                    write_json_str(out, lang)?;
                }
                if let Some(dir) = &l.dir {
                    sep(out)?;
                    out.write_all(b"\"its:dir\": ")?;
                    write_json_str(out, dir.as_str())?;
                }
                if let Some(dt) = &l.datatype {
                    sep(out)?;
                    out.write_all(b"\"datatype\": ")?;
                    write_json_str(out, &dt.0)?;
                }
            } else {
                // 字母序："datatype" < "its:dir" < "type" < "value" < "xml:lang"
                if let Some(dt) = &l.datatype {
                    sep(out)?;
                    out.write_all(b"\"datatype\": ")?;
                    write_json_str(out, &dt.0)?;
                }
                if let Some(dir) = &l.dir {
                    sep(out)?;
                    out.write_all(b"\"its:dir\": ")?;
                    write_json_str(out, dir.as_str())?;
                }
                sep(out)?;
                out.write_all(b"\"type\": \"literal\"")?;
                sep(out)?;
                out.write_all(b"\"value\": ")?;
                write_json_str(out, &l.lexical)?;
                if let Some(lang) = &l.lang {
                    sep(out)?;
                    out.write_all(b"\"xml:lang\": ")?;
                    write_json_str(out, lang)?;
                }
            }
            out.write_all(b"\n")?;
            write_indent(out, depth)?;
            out.write_all(b"}")
        }
        Term::Triple(tt) => {
            let pred_term = Term::NamedNode(NamedNode::new(tt.p.0.as_str()));
            out.write_all(b"{\n")?;
            write_indent(out, depth + 1)?;
            out.write_all(b"\"type\": \"triple\",\n")?;
            write_indent(out, depth + 1)?;
            out.write_all(b"\"value\": {\n")?;
            if preserve_order {
                write_indent(out, depth + 2)?;
                out.write_all(b"\"subject\": ")?;
                write_term_json_pretty(out, tt.s(), depth + 2, preserve_order)?;
                out.write_all(b",\n")?;
                write_indent(out, depth + 2)?;
                out.write_all(b"\"predicate\": ")?;
                write_term_json_pretty(out, &pred_term, depth + 2, preserve_order)?;
                out.write_all(b",\n")?;
                write_indent(out, depth + 2)?;
                out.write_all(b"\"object\": ")?;
                write_term_json_pretty(out, tt.o(), depth + 2, preserve_order)?;
                out.write_all(b"\n")?;
            } else {
                // 字母序："object" < "predicate" < "subject"
                write_indent(out, depth + 2)?;
                out.write_all(b"\"object\": ")?;
                write_term_json_pretty(out, tt.o(), depth + 2, preserve_order)?;
                out.write_all(b",\n")?;
                write_indent(out, depth + 2)?;
                out.write_all(b"\"predicate\": ")?;
                write_term_json_pretty(out, &pred_term, depth + 2, preserve_order)?;
                out.write_all(b",\n")?;
                write_indent(out, depth + 2)?;
                out.write_all(b"\"subject\": ")?;
                write_term_json_pretty(out, tt.s(), depth + 2, preserve_order)?;
                out.write_all(b"\n")?;
            }
            write_indent(out, depth + 1)?;
            out.write_all(b"}\n")?;
            write_indent(out, depth)?;
            out.write_all(b"}")
        }
    }
}

fn write_term_json_compact<W: Write + ?Sized>(
    out: &mut W,
    t: &Term,
    preserve_order: bool,
) -> io::Result<()> {
    match t {
        Term::NamedNode(n) => {
            out.write_all(b"{\"type\":\"uri\",\"value\":")?;
            write_json_str(out, &n.0)?;
            out.write_all(b"}")
        }
        Term::BlankNode(b) => {
            out.write_all(b"{\"type\":\"bnode\",\"value\":")?;
            write_json_str(out, b)?;
            out.write_all(b"}")
        }
        Term::Literal(l) => {
            out.write_all(b"{")?;
            let mut first = true;
            let mut sep = |out: &mut W| -> io::Result<()> {
                if !first {
                    out.write_all(b",")?;
                }
                first = false;
                Ok(())
            };
            if preserve_order {
                sep(out)?;
                out.write_all(b"\"type\":\"literal\"")?;
                sep(out)?;
                out.write_all(b"\"value\":")?;
                write_json_str(out, &l.lexical)?;
                if let Some(lang) = &l.lang {
                    sep(out)?;
                    out.write_all(b"\"xml:lang\":")?;
                    write_json_str(out, lang)?;
                }
                if let Some(dir) = &l.dir {
                    sep(out)?;
                    out.write_all(b"\"its:dir\":")?;
                    write_json_str(out, dir.as_str())?;
                }
                if let Some(dt) = &l.datatype {
                    sep(out)?;
                    out.write_all(b"\"datatype\":")?;
                    write_json_str(out, &dt.0)?;
                }
            } else {
                if let Some(dt) = &l.datatype {
                    sep(out)?;
                    out.write_all(b"\"datatype\":")?;
                    write_json_str(out, &dt.0)?;
                }
                if let Some(dir) = &l.dir {
                    sep(out)?;
                    out.write_all(b"\"its:dir\":")?;
                    write_json_str(out, dir.as_str())?;
                }
                sep(out)?;
                out.write_all(b"\"type\":\"literal\"")?;
                sep(out)?;
                out.write_all(b"\"value\":")?;
                write_json_str(out, &l.lexical)?;
                if let Some(lang) = &l.lang {
                    sep(out)?;
                    out.write_all(b"\"xml:lang\":")?;
                    write_json_str(out, lang)?;
                }
            }
            out.write_all(b"}")
        }
        Term::Triple(tt) => {
            let pred_term = Term::NamedNode(NamedNode::new(tt.p.0.as_str()));
            out.write_all(b"{\"type\":\"triple\",\"value\":{")?;
            if preserve_order {
                out.write_all(b"\"subject\":")?;
                write_term_json_compact(out, tt.s(), preserve_order)?;
                out.write_all(b",\"predicate\":")?;
                write_term_json_compact(out, &pred_term, preserve_order)?;
                out.write_all(b",\"object\":")?;
                write_term_json_compact(out, tt.o(), preserve_order)?;
            } else {
                out.write_all(b"\"object\":")?;
                write_term_json_compact(out, tt.o(), preserve_order)?;
                out.write_all(b",\"predicate\":")?;
                write_term_json_compact(out, &pred_term, preserve_order)?;
                out.write_all(b",\"subject\":")?;
                write_term_json_compact(out, tt.s(), preserve_order)?;
            }
            out.write_all(b"}}")
        }
    }
}

/// 增量流式文本写出格式（`#153` `RENA-DATASET-09`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectTextFormat {
    JsonPretty,
    JsonCompact,
    Xml,
    Csv,
    Tsv,
}

/// 单源按行流式 SELECT 结果写出器（零整包 DOM / 零中间行 `Vec<String>` 分配，严格传播 `io::Error`）
pub struct SelectRowWriter {
    format: SelectTextFormat,
    vars: Vec<String>,
    row_vars: Vec<String>,
    /// 预计算 `row_vars[i]` 对应 `vars` 的下标（`!preserve_order` 时对齐字母序零 `BTreeMap` 查找）
    row_var_to_var_idx: Vec<usize>,
    preserve_order: bool,
    row_count: usize,
}

impl SelectRowWriter {
    pub fn new(format: SelectTextFormat, vars: Vec<String>) -> Self {
        let preserve_order = serde_map_preserves_insertion_order();
        let mut row_vars: Vec<String> = Vec::with_capacity(vars.len());
        for v in &vars {
            if !row_vars.contains(v) {
                row_vars.push(v.clone());
            }
        }
        if !preserve_order {
            row_vars.sort();
        }
        let row_var_to_var_idx = row_vars
            .iter()
            .map(|rv| vars.iter().position(|v| v == rv).unwrap_or(0))
            .collect();
        Self {
            format,
            vars,
            row_vars,
            row_var_to_var_idx,
            preserve_order,
            row_count: 0,
        }
    }

    pub fn write_header<W: Write + ?Sized>(&mut self, out: &mut W) -> io::Result<()> {
        match self.format {
            SelectTextFormat::JsonPretty => {
                out.write_all(b"{\n  \"head\": {\n    \"vars\": ")?;
                if self.vars.is_empty() {
                    out.write_all(b"[]")?;
                } else {
                    out.write_all(b"[\n")?;
                    for (idx, v) in self.vars.iter().enumerate() {
                        if idx > 0 {
                            out.write_all(b",\n")?;
                        }
                        write_indent(out, 3)?;
                        write_json_str(out, v)?;
                    }
                    out.write_all(b"\n    ]")?;
                }
                out.write_all(b"\n  },\n  \"results\": {\n    \"bindings\": [")
            }
            SelectTextFormat::JsonCompact => {
                out.write_all(b"{\"head\":{\"vars\":[")?;
                for (idx, v) in self.vars.iter().enumerate() {
                    if idx > 0 {
                        out.write_all(b",")?;
                    }
                    write_json_str(out, v)?;
                }
                out.write_all(b"]},\"results\":{\"bindings\":[")
            }
            SelectTextFormat::Xml => {
                out.write_all(b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\n")?;
                out.write_all(SRX_ROOT_OPEN.as_bytes())?;
                out.write_all(b"<head>\n")?;
                for v in &self.vars {
                    out.write_all(b"<variable name=\"")?;
                    write_xml_attr(v, out)?;
                    out.write_all(b"\"/>\n")?;
                }
                out.write_all(b"</head>\n<results>\n")
            }
            SelectTextFormat::Csv => {
                for (idx, v) in self.vars.iter().enumerate() {
                    if idx > 0 {
                        out.write_all(b",")?;
                    }
                    write_csv_cell_str(v, out)?;
                }
                out.write_all(b"\r\n")
            }
            SelectTextFormat::Tsv => {
                for (idx, v) in self.vars.iter().enumerate() {
                    if idx > 0 {
                        out.write_all(b"\t")?;
                    }
                    out.write_all(b"?")?;
                    out.write_all(v.as_bytes())?;
                }
                out.write_all(b"\n")
            }
        }
    }

    pub fn write_row<W: Write + ?Sized>(&mut self, out: &mut W, row: &Bindings) -> io::Result<()> {
        write_formatted_row(
            self.format,
            &self.vars,
            &self.row_vars,
            self.preserve_order,
            &mut self.row_count,
            out,
            |idx| row.get(&self.vars[idx]),
            |idx| row.get(&self.row_vars[idx]),
        )
    }

    /// Issue `#147`: 按 `self.vars` 列顺序直接流式输出 `&[Option<Term>]` 行切片（零 `BTreeMap` 查找）
    pub fn write_row_slice<W: Write + ?Sized>(
        &mut self,
        out: &mut W,
        vals: &[Option<Term>],
    ) -> io::Result<()> {
        write_formatted_row(
            self.format,
            &self.vars,
            &self.row_vars,
            self.preserve_order,
            &mut self.row_count,
            out,
            |idx| vals.get(idx).and_then(Option::as_ref),
            |idx| {
                let var_idx = self.row_var_to_var_idx[idx];
                vals.get(var_idx).and_then(Option::as_ref)
            },
        )
    }

    pub fn write_footer<W: Write + ?Sized>(&mut self, out: &mut W) -> io::Result<()> {
        match self.format {
            SelectTextFormat::JsonPretty => {
                if self.row_count == 0 {
                    out.write_all(b"]\n  }\n}")
                } else {
                    out.write_all(b"\n    ]\n  }\n}")
                }
            }
            SelectTextFormat::JsonCompact => out.write_all(b"]}}"),
            SelectTextFormat::Xml => out.write_all(b"</results>\n</sparql>\n"),
            SelectTextFormat::Csv | SelectTextFormat::Tsv => Ok(()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_formatted_row<'a, W: Write + ?Sized>(
    format: SelectTextFormat,
    vars: &[String],
    row_vars: &[String],
    preserve_order: bool,
    row_count: &mut usize,
    out: &mut W,
    get_var: impl Fn(usize) -> Option<&'a Term>,
    get_row_var: impl Fn(usize) -> Option<&'a Term>,
) -> io::Result<()> {
    match format {
        SelectTextFormat::JsonPretty => {
            if *row_count == 0 {
                out.write_all(b"\n")?;
            } else {
                out.write_all(b",\n")?;
            }
            write_indent(out, 3)?;
            let mut any = false;
            for (idx, v) in row_vars.iter().enumerate() {
                if let Some(val) = get_row_var(idx) {
                    if !any {
                        out.write_all(b"{\n")?;
                        any = true;
                    } else {
                        out.write_all(b",\n")?;
                    }
                    write_indent(out, 4)?;
                    write_json_str(out, v)?;
                    out.write_all(b": ")?;
                    write_term_json_pretty(out, val, 4, preserve_order)?;
                }
            }
            if !any {
                out.write_all(b"{}")?;
            } else {
                out.write_all(b"\n")?;
                write_indent(out, 3)?;
                out.write_all(b"}")?;
            }
        }
        SelectTextFormat::JsonCompact => {
            if *row_count > 0 {
                out.write_all(b",")?;
            }
            out.write_all(b"{")?;
            let mut any = false;
            for (idx, v) in row_vars.iter().enumerate() {
                if let Some(val) = get_row_var(idx) {
                    if any {
                        out.write_all(b",")?;
                    }
                    any = true;
                    write_json_str(out, v)?;
                    out.write_all(b":")?;
                    write_term_json_compact(out, val, preserve_order)?;
                }
            }
            out.write_all(b"}")?;
        }
        SelectTextFormat::Xml => {
            out.write_all(b"<result>\n")?;
            for (idx, v) in vars.iter().enumerate() {
                if let Some(t) = get_var(idx) {
                    out.write_all(b"<binding name=\"")?;
                    write_xml_attr(v, out)?;
                    out.write_all(b"\">")?;
                    write_srx_term_io(t, out)?;
                    out.write_all(b"</binding>\n")?;
                }
            }
            out.write_all(b"</result>\n")?;
        }
        SelectTextFormat::Csv => {
            for idx in 0..vars.len() {
                if idx > 0 {
                    out.write_all(b",")?;
                }
                if let Some(t) = get_var(idx) {
                    write_csv_term_cell(t, out)?;
                }
            }
            out.write_all(b"\r\n")?;
        }
        SelectTextFormat::Tsv => {
            for idx in 0..vars.len() {
                if idx > 0 {
                    out.write_all(b"\t")?;
                }
                if let Some(t) = get_var(idx) {
                    write_tsv_term_io(t, out)?;
                }
            }
            out.write_all(b"\n")?;
        }
    }
    *row_count += 1;
    Ok(())
}

/// 流式美化序列化 SELECT 结果 JSON（零 `serde_json::Value` DOM 分配），输出与
/// `serde_json::to_string_pretty(&to_select_json(vars, rows))` 逐字节一致（含 `"value": ` 空格）。
pub fn to_select_json_string_pretty(vars: &[String], rows: &[Bindings]) -> String {
    let est = 128 + rows.len() * (vars.len().max(1) * 96);
    let mut out = Vec::with_capacity(est);
    let mut writer = SelectRowWriter::new(SelectTextFormat::JsonPretty, vars.to_vec());
    writer.write_header(&mut out).expect("Vec write infallible");
    for row in rows {
        writer
            .write_row(&mut out, row)
            .expect("Vec write infallible");
    }
    writer.write_footer(&mut out).expect("Vec write infallible");
    String::from_utf8(out).expect("streaming SPARQL JSON must be valid UTF-8")
}

/// 紧凑序列化 SELECT 结果 JSON（无缩进与换行），输出与 `serde_json::to_string(&to_select_json(vars, rows))` 逐字节一致
pub fn to_select_json_string_compact(vars: &[String], rows: &[Bindings]) -> String {
    let est = 64 + rows.len() * (vars.len().max(1) * 64);
    let mut out = Vec::with_capacity(est);
    let mut writer = SelectRowWriter::new(SelectTextFormat::JsonCompact, vars.to_vec());
    writer.write_header(&mut out).expect("Vec write infallible");
    for row in rows {
        writer
            .write_row(&mut out, row)
            .expect("Vec write infallible");
    }
    writer.write_footer(&mut out).expect("Vec write infallible");
    String::from_utf8(out).expect("streaming compact SPARQL JSON must be valid UTF-8")
}

/// 流式美化序列化 ASK 结果 JSON，输出与 `serde_json::to_string_pretty(&to_ask_json(has_results))` 逐字节一致
pub fn to_ask_json_string_pretty(has_results: bool) -> String {
    let b = if has_results { "true" } else { "false" };
    if serde_map_preserves_insertion_order() {
        format!("{{\n  \"head\": {{}},\n  \"boolean\": {b}\n}}")
    } else {
        format!("{{\n  \"boolean\": {b},\n  \"head\": {{}}\n}}")
    }
}

/// 紧凑序列化 ASK 结果 JSON，输出与 `serde_json::to_string(&to_ask_json(has_results))` 逐字节一致
pub fn to_ask_json_string_compact(has_results: bool) -> String {
    let b = if has_results { "true" } else { "false" };
    if serde_map_preserves_insertion_order() {
        format!("{{\"head\":{{}},\"boolean\":{b}}}")
    } else {
        format!("{{\"boolean\":{b},\"head\":{{}}}}")
    }
}

/// 单行绑定 → sparql-results+json 对象（按 vars 顺序取绑定值，未绑定变量跳过）
fn binding_row_json(vars: &[String], row: &Bindings) -> Value {
    let obj: serde_json::Map<String, Value> = vars
        .iter()
        .filter_map(|v| row.get(v).map(|val| (v.clone(), term_json(val))))
        .collect();
    Value::Object(obj)
}

/// Term → sparql-results+json 绑定值（精确类型映射，不做词法猜测）
fn term_json(t: &Term) -> Value {
    match t {
        Term::NamedNode(n) => json!({ "type": "uri", "value": n.0 }),
        Term::BlankNode(b) => json!({ "type": "bnode", "value": b }),
        Term::Literal(l) => {
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), Value::String("literal".into()));
            obj.insert("value".into(), Value::String(l.lexical.clone()));
            if let Some(lang) = &l.lang {
                obj.insert("xml:lang".into(), Value::String(lang.clone()));
            }
            // RDF 1.2 base direction（批 P / ADR-P1）：dir 置位 → its:dir 键
            //（SPARQL 1.2 Results JSON；canonical 不变式 dir ⇒ lang 伴生）
            if let Some(dir) = &l.dir {
                obj.insert("its:dir".into(), Value::String(dir.as_str().into()));
            }
            if let Some(dt) = &l.datatype {
                obj.insert("datatype".into(), Value::String(dt.0.clone()));
            }
            Value::Object(obj)
        }
        // 批 Q1：SPARQL 1.2 Results JSON triple 形态
        // {"type":"triple","value":{"subject":…,"predicate":…,"object":…}} 递归
        Term::Triple(tt) => json!({
            "type": "triple",
            "value": {
                "subject": term_json(tt.s()),
                "predicate": term_json(&Term::NamedNode(NamedNode::new(tt.p.0.as_str()))),
                "object": term_json(tt.o()),
            }
        }),
    }
}

/// ASK 结果（W3C SPARQL Results JSON ASK 形态：`{"head": {}, "boolean": bool}`，ADR-D11）
pub fn to_ask_json(has_results: bool) -> Value {
    json!({ "head": {}, "boolean": has_results })
}

// ===================== 批 AF（ADR-AF2）：srx / CSV / TSV 出口 =====================

/// srx 根元素（命名空间 + ITS 前缀——dir 字面量的 its:dir 属性承载命名空间声明，
/// 无 dir 数据时声明闲置无害，统一写省分支）
const SRX_ROOT_OPEN: &str = concat!(
    "<sparql xmlns=\"http://www.w3.org/2005/sparql-results#\"",
    " xmlns:its=\"http://www.w3.org/2005/11/its\"",
    " its:version=\"2.0\">\n"
);

/// SELECT 结果 srx（SPARQL Query Results XML Format）：
/// `<?xml?><sparql><head><variable/>…</head><results><result><binding/>…`
pub fn to_select_xml(vars: &[String], rows: &[Bindings]) -> String {
    let mut out = Vec::with_capacity(256 + rows.len() * (vars.len().max(1) * 64));
    let mut writer = SelectRowWriter::new(SelectTextFormat::Xml, vars.to_vec());
    writer.write_header(&mut out).expect("Vec write infallible");
    for row in rows {
        writer
            .write_row(&mut out, row)
            .expect("Vec write infallible");
    }
    writer.write_footer(&mut out).expect("Vec write infallible");
    String::from_utf8(out).expect("streaming SPARQL XML must be valid UTF-8")
}

/// ASK 结果 srx（`<head/>` + `<boolean>true|false</boolean>`）
pub fn to_ask_xml(has_results: bool) -> String {
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    s.push_str(SRX_ROOT_OPEN);
    s.push_str("<head/>\n");
    s.push_str(&format!("<boolean>{has_results}</boolean>\n</sparql>\n"));
    s
}

/// srx term 元素流式写入（与 w3c runner parse_srx_value 镜像）
fn write_srx_term_io<W: Write + ?Sized>(t: &Term, out: &mut W) -> io::Result<()> {
    match t {
        Term::NamedNode(n) => {
            out.write_all(b"<uri>")?;
            write_xml_text(&n.0, out)?;
            out.write_all(b"</uri>")
        }
        Term::BlankNode(b) => {
            out.write_all(b"<bnode>")?;
            write_xml_text(b.strip_prefix("_:").unwrap_or(b), out)?;
            out.write_all(b"</bnode>")
        }
        Term::Literal(l) => {
            out.write_all(b"<literal")?;
            if let Some(lang) = &l.lang {
                out.write_all(b" xml:lang=\"")?;
                write_xml_attr(lang, out)?;
                out.write_all(b"\"")?;
                if let Some(d) = &l.dir {
                    out.write_all(b" its:dir=\"")?;
                    out.write_all(d.as_str().as_bytes())?;
                    out.write_all(b"\"")?;
                }
            } else if let Some(dt) = &l.datatype {
                out.write_all(b" datatype=\"")?;
                write_xml_attr(&dt.0, out)?;
                out.write_all(b"\"")?;
            }
            out.write_all(b">")?;
            write_xml_text(&l.lexical, out)?;
            out.write_all(b"</literal>")
        }
        Term::Triple(tt) => {
            out.write_all(b"<triple><subject>")?;
            write_srx_term_io(tt.s(), out)?;
            out.write_all(b"</subject><predicate>")?;
            write_srx_term_io(&Term::NamedNode(NamedNode::new(tt.p.0.as_str())), out)?;
            out.write_all(b"</predicate><object>")?;
            write_srx_term_io(tt.o(), out)?;
            out.write_all(b"</object></triple>")
        }
    }
}

/// XML 文本位转义流式写入（& < >）
fn write_xml_text<W: Write + ?Sized>(src: &str, out: &mut W) -> io::Result<()> {
    let mut start = 0usize;
    for (idx, b) in src.bytes().enumerate() {
        let esc: &[u8] = match b {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            _ => continue,
        };
        if idx > start {
            out.write_all(&src.as_bytes()[start..idx])?;
        }
        out.write_all(esc)?;
        start = idx + 1;
    }
    if start < src.len() {
        out.write_all(&src.as_bytes()[start..])?;
    }
    Ok(())
}

/// XML 属性值转义流式写入（& < > "）
fn write_xml_attr<W: Write + ?Sized>(src: &str, out: &mut W) -> io::Result<()> {
    let mut start = 0usize;
    for (idx, b) in src.bytes().enumerate() {
        let esc: &[u8] = match b {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'"' => b"&quot;",
            _ => continue,
        };
        if idx > start {
            out.write_all(&src.as_bytes()[start..idx])?;
        }
        out.write_all(esc)?;
        start = idx + 1;
    }
    if start < src.len() {
        out.write_all(&src.as_bytes()[start..])?;
    }
    Ok(())
}

/// SELECT 结果 CSV（W3C SPARQL 1.1 Query Results CSV and TSV Formats §3）：
/// 零行内 `Vec<String>` 分配直写流，行尾 CRLF；未绑定 = 空单元格
pub fn to_select_csv(vars: &[String], rows: &[Bindings]) -> String {
    let mut out = Vec::with_capacity(64 + rows.len() * (vars.len().max(1) * 32));
    let mut writer = SelectRowWriter::new(SelectTextFormat::Csv, vars.to_vec());
    writer.write_header(&mut out).expect("Vec write infallible");
    for row in rows {
        writer
            .write_row(&mut out, row)
            .expect("Vec write infallible");
    }
    writer.write_footer(&mut out).expect("Vec write infallible");
    String::from_utf8(out).expect("streaming SPARQL CSV must be valid UTF-8")
}

/// ASK 结果 CSV（单行 true/false + CRLF——套件无 ASK·CSV 期望文件，Jena 同形）
pub fn to_ask_csv(has_results: bool) -> String {
    format!("{has_results}\r\n")
}

/// CSV 格级流式引号转义（RFC 4180：含 `"`/`,`/CR/LF 才包裹，内部引号倍增）
fn write_csv_cell_str<W: Write + ?Sized>(v: &str, out: &mut W) -> io::Result<()> {
    if v.as_bytes()
        .iter()
        .any(|&b| matches!(b, b'"' | b',' | b'\r' | b'\n'))
    {
        out.write_all(b"\"")?;
        let mut start = 0usize;
        for (idx, b) in v.bytes().enumerate() {
            if b == b'"' {
                if idx > start {
                    out.write_all(&v.as_bytes()[start..idx])?;
                }
                out.write_all(b"\"\"")?;
                start = idx + 1;
            }
        }
        if start < v.len() {
            out.write_all(&v.as_bytes()[start..])?;
        }
        out.write_all(b"\"")
    } else {
        out.write_all(v.as_bytes())
    }
}

/// CSV term 流式写出（W3C SPARQL 1.2 Results CSV/TSV 规范）
fn write_csv_term_cell<W: Write + ?Sized>(t: &Term, out: &mut W) -> io::Result<()> {
    match t {
        Term::NamedNode(n) => write_csv_cell_str(&n.0, out),
        Term::BlankNode(b) => {
            if b.starts_with("_:") {
                write_csv_cell_str(b, out)
            } else {
                let mut prefixed = String::with_capacity(b.len() + 2);
                prefixed.push_str("_:");
                prefixed.push_str(b);
                write_csv_cell_str(&prefixed, out)
            }
        }
        Term::Literal(l) => write_csv_cell_str(&l.lexical, out),
        Term::Triple(_) => {
            let mut buf = Vec::new();
            write_tsv_term_io(t, &mut buf)?;
            let s = std::str::from_utf8(&buf).map_err(io::Error::other)?;
            write_csv_cell_str(s, out)
        }
    }
}

/// SELECT 结果 TSV（同规范 §2）：零行内 `Vec<String>` 分配直写流，行尾 LF；未绑定 = 空单元格
pub fn to_select_tsv(vars: &[String], rows: &[Bindings]) -> String {
    let mut out = Vec::with_capacity(64 + rows.len() * (vars.len().max(1) * 36));
    let mut writer = SelectRowWriter::new(SelectTextFormat::Tsv, vars.to_vec());
    writer.write_header(&mut out).expect("Vec write infallible");
    for row in rows {
        writer
            .write_row(&mut out, row)
            .expect("Vec write infallible");
    }
    writer.write_footer(&mut out).expect("Vec write infallible");
    String::from_utf8(out).expect("streaming SPARQL TSV must be valid UTF-8")
}

/// ASK 结果 TSV（单行 true/false + LF）
pub fn to_ask_tsv(has_results: bool) -> String {
    format!("{has_results}\n")
}

/// TSV term 词法流式写入（SPARQL 词法；字面量恒带引号，dir 字面量 `@en--ltr` 与 Turtle 1.2 一致）
fn write_tsv_term_io<W: Write + ?Sized>(t: &Term, out: &mut W) -> io::Result<()> {
    match t {
        Term::NamedNode(n) => {
            out.write_all(b"<")?;
            out.write_all(n.0.as_bytes())?;
            out.write_all(b">")
        }
        Term::BlankNode(b) => out.write_all(b.as_bytes()),
        Term::Literal(l) => {
            out.write_all(b"\"")?;
            let mut start = 0usize;
            for (idx, c) in l.lexical.char_indices() {
                let esc: Option<&[u8]> = match c {
                    '\t' => Some(b"\\t"),
                    '\u{08}' => Some(b"\\b"),
                    '\n' => Some(b"\\n"),
                    '\r' => Some(b"\\r"),
                    '\u{0C}' => Some(b"\\f"),
                    '"' => Some(b"\\\""),
                    '\\' => Some(b"\\\\"),
                    _ => None,
                };
                if let Some(e) = esc {
                    if idx > start {
                        out.write_all(&l.lexical.as_bytes()[start..idx])?;
                    }
                    out.write_all(e)?;
                    start = idx + c.len_utf8();
                } else if (c as u32) < 0x20 {
                    if idx > start {
                        out.write_all(&l.lexical.as_bytes()[start..idx])?;
                    }
                    write!(out, "\\u{:04X}", c as u32)?;
                    start = idx + c.len_utf8();
                }
            }
            if start < l.lexical.len() {
                out.write_all(&l.lexical.as_bytes()[start..])?;
            }
            out.write_all(b"\"")?;
            if let Some(lang) = &l.lang {
                out.write_all(b"@")?;
                out.write_all(lang.as_bytes())?;
                if let Some(d) = &l.dir {
                    out.write_all(b"--")?;
                    out.write_all(d.as_str().as_bytes())?;
                }
            } else if let Some(dt) = &l.datatype {
                out.write_all(b"^^<")?;
                out.write_all(dt.0.as_bytes())?;
                out.write_all(b">")?;
            }
            Ok(())
        }
        Term::Triple(tt) => {
            out.write_all(b"<<( ")?;
            write_tsv_term_io(tt.s(), out)?;
            out.write_all(b" <")?;
            out.write_all(tt.p.0.as_bytes())?;
            out.write_all(b"> ")?;
            write_tsv_term_io(tt.o(), out)?;
            out.write_all(b" )>>")
        }
    }
}

/// CONSTRUCT：模板实例化为 Quad 列表（ADR-D11：CONSTRUCT→RDF）
///
/// 按 `QueryForm::Construct.template` 的每个 TriplePattern，用绑定行的变量值替换
/// 模板变量生成 Quad；三项任一不可解析（未绑定变量/谓语为路径表达式）则跳过该模板项。
/// RDF 图为集合语义：重复实例化的 Quad 只保留一份。
/// 模板中的变量谓语 `?p`（AST 编码为 Path(Iri("?p")) 占位）按行绑定解析——
/// CONSTRUCT WHERE 简写与变量谓语模板依赖此（W3C construct 套件）。
/// 模板匿名 bnode（`[]`/集合脱糖产物，TermPat::BlankNode）按行重命名 fresh 标签——
/// 每行实例化独立 bnode（W3C constructlist 覆盖），跨行去重才不会误并。
pub fn construct_to_quads(alg: &Algebra, rows: &[Bindings]) -> Vec<Quad> {
    let template = match &alg.form {
        QueryForm::Construct { template } => template,
        _ => return vec![],
    };
    let mut out: Vec<Quad> = Vec::new();
    for (row_idx, row) in rows.iter().enumerate() {
        for tp in template {
            // 批 Q1（ADR-Q3）：模板位 Reified → 每解 fresh reifier + reifies 展开
            // 侧通道（extra 收集后并入去重输出）
            let mut extra: Vec<Quad> = Vec::new();
            if let (Some(s), Some(p), Some(o)) = (
                resolve_term_pat_ex(&tp.s, row, row_idx, &mut extra),
                resolve_predicate(&tp.p, row),
                resolve_term_pat_ex(&tp.o, row, row_idx, &mut extra),
            ) {
                let quad = Quad { s, p, o, g: None };
                if !out.contains(&quad) {
                    out.push(quad);
                }
            }
            for q in extra {
                if !out.contains(&q) {
                    out.push(q);
                }
            }
        }
    }
    out
}

/// DESCRIBE：对称闭合（v1 简化：返回目标作为主语的所有 Quad，ADR-D11：DESCRIBE→RDF）
///
/// 目标为 IRI 时直接查；目标为变量时取绑定行里该变量的所有值。默认图读取失败
/// 时返回空（不向上传播存储错误——DESCRIBE 描述本身为实现定义，v1 从简）。
pub fn describe_to_quads<D: Dataset>(ds: &D, alg: &Algebra, rows: &[Bindings]) -> Vec<Quad> {
    let targets = match &alg.form {
        QueryForm::Describe { targets } => targets,
        _ => return vec![],
    };
    let g = match ds.default_graph() {
        Ok(g) => g,
        Err(_) => return vec![],
    };
    let mut out: Vec<Quad> = Vec::new();
    for target in targets {
        let terms: Vec<Term> = match target {
            TermPat::Iri(s) => vec![Term::NamedNode(NamedNode::new(s.clone()))],
            TermPat::Var(v) => rows.iter().filter_map(|r| r.get(v).cloned()).collect(),
            // 字面量/空节点不作 DESCRIBE 目标（v1 简化）
            _ => vec![],
        };
        for t in terms {
            for q in g.quads(Some(&t), None, None) {
                if !out.contains(&q) {
                    out.push(q);
                }
            }
        }
    }
    out
}

/// 模板项（TermPat）+ 绑定行 → 具体 Term；未绑定变量返回 None（该模板项跳过）。
/// 模板 bnode 按行重命名（`_r{row_idx}` 后缀）：每行实例化独立 bnode。
fn resolve_term_pat(pat: &TermPat, row: &Bindings, row_idx: usize) -> Option<Term> {
    resolve_term_pat_ex(pat, row, row_idx, &mut Vec::new())
}

fn hex_encode_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// 批 Q1：扩展实例化（extra = 模板位 Reified 的 reifies 展开 quad 收集侧通道）
#[allow(clippy::too_many_arguments)]
fn resolve_term_pat_ex(
    pat: &TermPat,
    row: &Bindings,
    row_idx: usize,
    extra: &mut Vec<Quad>,
) -> Option<Term> {
    match pat {
        TermPat::Iri(s) => Some(Term::NamedNode(NamedNode::new(s.clone()))),
        TermPat::Var(v) => row.get(v).cloned(),
        TermPat::Literal(lex, dt, lang, dir) => Some(Term::Literal(Literal {
            lexical: lex.clone(),
            datatype: dt.clone(),
            lang: lang.clone(),
            dir: *dir,
        })),
        TermPat::BlankNode(b) => {
            // 批 Q1b T4（construct-5 锚，Jena 6.1.0 实证）：CONSTRUCT WHERE 简写
            // annotation 的 fresh reifier 占位（`__rena_cw_{持有者变量名}`）以
            // **持有者绑定值**键控——同数据 reifier 的多行匹配（内容三元组亦命中
            // reifies 边的次生行）共享同一 fresh，quad 去重自然收敛；
            // Issue #107：输出迁移至合法非 `__` 前缀（`bcwa_<hex>` / `bcon_`）。
            if let Some(holder) = b.strip_prefix("__rena_cw_") {
                let key = match row.get(holder) {
                    Some(Term::BlankNode(l)) => format!("b{l}"),
                    Some(Term::NamedNode(n)) => format!("i{}", n.0),
                    // 防御：literal/triple 持有者在 reifies 语义下不可达
                    Some(t) => format!("o{t:?}"),
                    None => return None,
                };
                Some(Term::BlankNode(format!(
                    "bcwa_{}",
                    hex_encode_bytes(key.as_bytes())
                )))
            } else {
                let clean = b.strip_prefix("_:").unwrap_or(b);
                if clean.starts_with("__") {
                    Some(Term::BlankNode(format!("bcon_{row_idx}_{clean}")))
                } else {
                    Some(Term::BlankNode(format!("{clean}_r{row_idx}")))
                }
            }
        }
        // 批 Q1：triple term 模板项三员递归实例化；Reified 模板位 = fresh reifier
        // 构造（ADR-Q3，T4 落地——本函数签名单 Term，reifies quad 侧通道 T4 加）
        // 批 Q1b T4：谓语可变量（行绑定解析须 IRI——annotation-reifier-08 /
        // 模板 annotation 约束形态锚；与 update 侧 bind_template_term_ex 同步修）
        TermPat::TripleTerm(tt) => Some(Term::Triple(std::sync::Arc::new(
            rena_rdf::triple_term::TripleTerm::new(
                resolve_term_pat(&tt.s, row, row_idx)?,
                match &tt.p {
                    TermPat::Iri(i) => rena_rdf::term::NamedNode::new(i.clone()),
                    TermPat::Var(v) => match row.get(v) {
                        Some(Term::NamedNode(n)) => n.clone(),
                        _ => return None,
                    },
                    _ => return None,
                },
                resolve_term_pat(&tt.o, row, row_idx)?,
            ),
        ))),
        // 批 Q1（ADR-Q3）：每解 fresh reifier（`bcst_{row_idx}_{标签}`）+ 向
        // extra 产出 `reifier rdf:reifies <<( 三员实例化 )>>`（update-1/expr-01 锚）
        TermPat::Reified(m) => {
            let s = resolve_term_pat_ex(&m.s, row, row_idx, extra)?;
            // 谓语可变量（`<< ?s ?p ?o >>`——行绑定解析；须 IRI 值）
            let p = match &m.p {
                TermPat::Iri(i) => NamedNode::new(i.clone()),
                TermPat::Var(v) => match row.get(v) {
                    Some(Term::NamedNode(n)) => n.clone(),
                    _ => return None,
                },
                _ => return None,
            };
            let o = resolve_term_pat_ex(&m.o, row, row_idx, extra)?;
            let reifier = Term::BlankNode(format!("bcst_{row_idx}_{}", reifier_tag_counter(extra)));
            extra.push(Quad {
                g: None,
                s: reifier.clone(),
                p: NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
                o: Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
                    s, p, o,
                ))),
            });
            Some(reifier)
        }
    }
}

/// 模板谓语：具名 IRI 直接实例化；变量谓语（`?p`，AST 编码 Path(Iri("?p")) 占位）
/// 按行绑定解析为 NamedNode；路径表达式在 CONSTRUCT 模板中非法（跳过）
fn resolve_predicate(p: &PredicatePat, row: &Bindings) -> Option<NamedNode> {
    match p {
        PredicatePat::Iri(s) => Some(NamedNode::new(s.clone())),
        PredicatePat::Path(crate::ast::PathExpr::Iri(s)) if s.starts_with('?') => {
            match row.get(&s[1..]) {
                Some(Term::NamedNode(n)) => Some(n.clone()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// reifier 标签计数（批 Q1）：以侧通道现有条数为序保证同解内多 Reified 项互异
fn reifier_tag_counter(extra: &[Quad]) -> usize {
    extra.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_rdf::term::{BaseDir, Literal};

    // 覆盖:批 P T1（ADR-P1）——dir 字面量结果 JSON 携带 its:dir 键
    //（SPARQL 1.2 Results JSON；lang-basedir .srj 期望文件实证形态）
    #[test]
    fn dir_literal_json_has_its_dir() {
        let t = Term::Literal(Literal {
            lexical: "abc".into(),
            datatype: None,
            lang: Some("en".into()),
            dir: Some(BaseDir::Ltr),
        });
        let v = term_json(&t);
        assert_eq!(v.get("xml:lang").and_then(|x| x.as_str()), Some("en"));
        assert_eq!(v.get("its:dir").and_then(|x| x.as_str()), Some("ltr"));
        // 无 dir 字面量不得携带 its:dir（零退化面）
        let plain = term_json(&Term::Literal(Literal {
            lexical: "abc".into(),
            datatype: None,
            lang: Some("en".into()),
            dir: None,
        }));
        assert!(plain.get("its:dir").is_none());
    }

    // 覆盖:批 AF（ADR-AF2）——srx 出口结构 + 词法转义镜像（parse_srx 钉版）
    #[test]
    fn af_srx_structure_and_lexical_forms() {
        let mut row = Bindings::new();
        row.insert(
            "x".into(),
            Term::NamedNode(NamedNode::new("http://ex/a&b<c>")),
        );
        row.insert(
            "y".into(),
            Term::Literal(Literal {
                lexical: "a<b & \"q\"".into(),
                datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
                lang: None,
                dir: None,
            }),
        );
        row.insert("z".into(), Term::BlankNode("_:b1".into()));
        let vars = vec!["x".to_string(), "y".to_string(), "z".to_string()];
        let s = to_select_xml(&vars, &[row]);
        assert!(s.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<sparql xmlns=\"http://www.w3.org/2005/sparql-results#\" xmlns:its=\"http://www.w3.org/2005/11/its\" its:version=\"2.0\""));
        assert!(s.contains("<variable name=\"x\"/>"));
        assert!(s.contains("<uri>http://ex/a&amp;b&lt;c&gt;</uri>"));
        assert!(s.contains(
            "<literal datatype=\"http://www.w3.org/2001/XMLSchema#integer\">a&lt;b &amp; \"q\"</literal>"
        ));
        // bnode 剥 `_:` 前缀（srx 规范裸标签）
        assert!(s.contains("<bnode>b1</bnode>"));
        // ASK 形态
        let ask = to_ask_xml(true);
        assert!(ask.contains("<head/>"));
        assert!(ask.contains("<boolean>true</boolean>"));
    }

    // 覆盖:批 AF（ADR-AF2）——dir/lang 字面量 srx 属性（its:dir 镜像）
    #[test]
    fn af_srx_dir_literal_attrs() {
        let mut row = Bindings::new();
        row.insert(
            "x".into(),
            Term::Literal(Literal {
                lexical: "abc".into(),
                datatype: None,
                lang: Some("en".into()),
                dir: Some(BaseDir::Rtl),
            }),
        );
        let s = to_select_xml(&["x".to_string()], &[row]);
        assert!(s.contains("<literal xml:lang=\"en\" its:dir=\"rtl\">abc</literal>"));
    }

    // 覆盖:批 AF（ADR-AF2）——CSV 引号转义 + 后缀词法 + 未绑定空单元格
    #[test]
    fn af_csv_quoting_and_suffixes() {
        let mut row = Bindings::new();
        row.insert(
            "a".into(),
            Term::Literal(Literal {
                lexical: "say \"hi\", ok".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        );
        row.insert(
            "b".into(),
            Term::Literal(Literal {
                lexical: "42".into(),
                datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
                lang: None,
                dir: None,
            }),
        );
        // c 未绑定
        let vars = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let s = to_select_csv(&vars, &[row]);
        assert_eq!(s, "a,b,c\r\n\"say \"\"hi\"\", ok\",42,\r\n");
    }

    // 覆盖:批 AF（ADR-AF2）——TSV 头 `?` 前缀 + Turtle 转义 + triple term `<<( )>>`
    #[test]
    fn af_tsv_header_escapes_and_triple_term() {
        let tt = rena_rdf::triple_term::TripleTerm::new(
            Term::BlankNode("_:s1".into()),
            NamedNode::new("http://ex/p"),
            Term::Literal(Literal {
                lexical: "tab\there".into(),
                datatype: None,
                lang: Some("en".into()),
                dir: None,
            }),
        );
        let mut row = Bindings::new();
        row.insert("x".into(), Term::Triple(std::sync::Arc::new(tt)));
        let s = to_select_tsv(&["x".to_string()], &[row]);
        assert_eq!(s, "?x\n<<( _:s1 <http://ex/p> \"tab\\there\"@en )>>\n");
        // ASK 单行形态
        assert_eq!(to_ask_tsv(false), "false\n");
        assert_eq!(to_ask_csv(true), "true\r\n");
    }

    #[test]
    fn streaming_select_and_ask_json_match_serde_pretty_byte_for_byte() {
        let vars = vec![
            "s".to_string(),
            "lit".to_string(),
            "langdir".to_string(),
            "dt".to_string(),
            "b".to_string(),
            "tt".to_string(),
            "missing".to_string(),
        ];
        let mut r1 = Bindings::new();
        r1.insert("s".into(), Term::NamedNode(NamedNode::new("http://ex/n1")));
        r1.insert(
            "lit".into(),
            Term::Literal(Literal {
                lexical: "line1\n\"q\"\\slash\t\x08".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        );
        r1.insert(
            "langdir".into(),
            Term::Literal(Literal {
                lexical: "hello".into(),
                datatype: None,
                lang: Some("ar".into()),
                dir: Some(BaseDir::Rtl),
            }),
        );
        r1.insert(
            "dt".into(),
            Term::Literal(Literal {
                lexical: "42".into(),
                datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
                lang: None,
                dir: None,
            }),
        );
        r1.insert("b".into(), Term::BlankNode("_:b0".into()));
        r1.insert(
            "tt".into(),
            Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
                Term::NamedNode(NamedNode::new("http://ex/a")),
                NamedNode::new("http://ex/p"),
                Term::Literal(Literal {
                    lexical: "inner".into(),
                    datatype: None,
                    lang: Some("en".into()),
                    dir: Some(BaseDir::Ltr),
                }),
            ))),
        );
        let r2 = Bindings::new();
        for (v, rs) in [
            (vec![], vec![]),
            (vars.clone(), vec![]),
            (vars.clone(), vec![r2.clone()]),
            (vars, vec![r1, r2]),
        ] {
            let expected = serde_json::to_string_pretty(&to_select_json(&v, &rs)).unwrap();
            let actual = to_select_json_string_pretty(&v, &rs);
            assert_eq!(actual, expected);
        }
        assert_eq!(
            to_ask_json_string_pretty(true),
            serde_json::to_string_pretty(&to_ask_json(true)).unwrap()
        );
        assert_eq!(
            to_ask_json_string_pretty(false),
            serde_json::to_string_pretty(&to_ask_json(false)).unwrap()
        );
    }
}
