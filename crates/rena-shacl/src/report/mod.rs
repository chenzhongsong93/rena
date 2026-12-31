//! 验证报告（详设 §3.3.5：ValidationReport 实体 + 序列化双形态）。
//! T2：结构；T4：to_quads/to_turtle/to_sparql_json（ADR-F6）。

pub mod result;

pub use result::ValidationResult;

/// 验证报告（详设 §3.3.8；truncated/warnings 为本批追加字段，ADR-F6，T6 回刷详设）
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ValidationReport {
    /// conforms：无「默认不允许集」severity（sh:Violation/sh:Warning/sh:Info）的结果条目
    /// ——SHACL 1.2 shacl12-core 默认集原文（批 R T5，ADR-R7；sh:Debug/sh:Trace/集外
    /// 自定义 severity 不破坏 conforms，severity-004/005 实证；1.1 套件 severity-001/002
    /// 的 Warning/Info 结果同口径破坏 conforms，双套件零冲突）。嵌套 conforms 信号
    /// （conforms_to）维持「任何 result」口径不变（C1）。
    pub conforms: bool,
    /// 每违例一条
    pub results: Vec<ValidationResult>,
    /// 报告条数上限截断标注（详设 §3.3.3「超出截断并标注」）
    pub truncated: bool,
    /// Violation 级违例出现标记（422 消费方过滤辅助：截断丢条目也不丢信号；
    /// 只计入主报告路径——conforms_to 嵌套/丢弃型求值不累计，避免报告内零
    /// Violation 条目而信号为真的倒挂，批 F T3 质量评审 Important1；
    /// conforms 判定不消费本字段，C1）
    pub has_violation: bool,
    /// WARN 通道（未知组件忽略、strange path 多谓语并存、qualified 参数无
    /// qualifiedValueShape 忽略、非法 pattern 跳过；详设 §3.3.8「非错误」）
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// T4：序列化双形态（ADR-F6）
// ---------------------------------------------------------------------------

use crate::shape::property_shape::{path_canonical, PathExpr};
use crate::shape::{rdf_nn, sh, xsd_nn};
use rena_rdf::error::RdfError;
use rena_rdf::serializer::{turtle::TurtleSerializer, RdfSerializer};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};

impl ValidationReport {
    /// sh:ValidationReport RDF（与套件 mf:result 期望报告同构形态，ADR-F6）：
    /// bnode 报告节点 + 每条结果 bnode 条目；复合 path 按 sh: 结构物化 bnode。
    pub fn to_quads(&self) -> Vec<Quad> {
        let mut out = Vec::new();
        let report = Term::BlankNode("_:report".into());
        out.push(Quad::triple(
            report.clone(),
            rdf_nn("type"),
            Term::NamedNode(sh("ValidationReport")),
        ));
        out.push(Quad::triple(
            report.clone(),
            sh("conforms"),
            bool_literal(self.conforms),
        ));
        let mut seq = 0usize;
        for r in &self.results {
            let rb = Term::BlankNode(format!("_:r{seq}"));
            seq += 1;
            out.push(Quad::triple(report.clone(), sh("result"), rb.clone()));
            result_quads(r, &rb, &mut out, &mut seq);
        }
        out
    }

    /// Turtle 序列化（批 C TurtleSerializer；接口文档 §1.4 形态一）
    pub fn to_turtle(&self) -> Result<String, RdfError> {
        let mut buf: Vec<u8> = Vec::new();
        TurtleSerializer.serialize(&mut self.to_quads().into_iter(), &mut buf)?;
        Ok(String::from_utf8(buf).expect("Turtle 输出恒为 UTF-8"))
    }

    /// sparql-results+json（接口文档 §1.4 形态二；ADR-F6）：
    /// head.vars 七列 + head.conforms 扩展键（W3C schema 外扩注，T6 回刷接口文档 §1.4）。
    pub fn to_sparql_json(&self) -> serde_json::Value {
        use serde_json::{json, Value};
        let bindings: Vec<Value> = self
            .results
            .iter()
            .map(|r| {
                let mut row = serde_json::Map::new();
                row.insert("focusNode".into(), term_json(&r.focus_node));
                if let Some(p) = &r.result_path {
                    row.insert(
                        "resultPath".into(),
                        match p {
                            PathExpr::Predicate(n) => json!({"type":"uri","value":n.0}),
                            other => json!({"type":"literal","value":path_canonical(other)}),
                        },
                    );
                }
                if let Some(v) = &r.value {
                    row.insert("value".into(), term_json(v));
                }
                row.insert(
                    "severity".into(),
                    term_json(&Term::NamedNode(r.severity.clone())),
                );
                row.insert("sourceShape".into(), term_json(&r.source_shape));
                row.insert(
                    "sourceConstraintComponent".into(),
                    term_json(&Term::NamedNode(r.source_constraint_component.clone())),
                );
                // 多 sh:message 仅取首条的 v1 简化（ADR-F6 如实登记 M3；
                // Turtle 形态全量保留，T6 接口文档补注同步）
                if let Some(m) = r.messages.first() {
                    row.insert("message".into(), term_json(&Term::Literal(m.clone())));
                }
                Value::Object(row)
            })
            .collect();
        json!({
            "head": {
                "vars": ["focusNode","resultPath","value","severity","sourceShape","sourceConstraintComponent","message"],
                "conforms": self.conforms,
            },
            "results": { "bindings": bindings },
        })
    }
}

/// 布尔字面量（xsd:boolean）
fn bool_literal(b: bool) -> Term {
    Term::Literal(Literal {
        lexical: b.to_string(),
        datatype: Some(xsd_nn("boolean")),
        lang: None,

        dir: None,
    })
}

/// 单条结果 → bnode 物化（批 R T5 抽为递归函数：sh:detail 内层结果同构序列化——
/// memberShape-001/uniqueMembers-001 期望报告的嵌套 sh:detail 形态）
fn result_quads(r: &ValidationResult, rb: &Term, out: &mut Vec<Quad>, seq: &mut usize) {
    out.push(Quad::triple(
        rb.clone(),
        rdf_nn("type"),
        Term::NamedNode(sh("ValidationResult")),
    ));
    out.push(Quad::triple(
        rb.clone(),
        sh("focusNode"),
        r.focus_node.clone(),
    ));
    if let Some(p) = &r.result_path {
        let pt = path_to_term(p, out, seq);
        out.push(Quad::triple(rb.clone(), sh("resultPath"), pt));
    }
    if let Some(v) = &r.value {
        out.push(Quad::triple(rb.clone(), sh("value"), v.clone()));
    }
    out.push(Quad::triple(
        rb.clone(),
        sh("sourceConstraintComponent"),
        Term::NamedNode(r.source_constraint_component.clone()),
    ));
    out.push(Quad::triple(
        rb.clone(),
        sh("sourceShape"),
        r.source_shape.clone(),
    ));
    // SHACL 1.2（批 R T5）：sh:sourceConstraint（约束位表达式组件）
    if let Some(sc) = &r.source_constraint {
        out.push(Quad::triple(rb.clone(), sh("sourceConstraint"), sc.clone()));
    }
    out.push(Quad::triple(
        rb.clone(),
        sh("resultSeverity"),
        Term::NamedNode(r.severity.clone()),
    ));
    for m in &r.messages {
        out.push(Quad::triple(
            rb.clone(),
            sh("resultMessage"),
            Term::Literal(m.clone()),
        ));
    }
    // SHACL 1.2（批 R T5）：sh:detail 递归物化
    for d in &r.detail {
        let db = Term::BlankNode(format!("_:r{seq}"));
        *seq += 1;
        out.push(Quad::triple(rb.clone(), sh("detail"), db.clone()));
        result_quads(d, &db, out, seq);
    }
}

/// 复合 path → sh: 结构 bnode 物化（path-strange-001 期望报告同构形态）
fn path_to_term(p: &PathExpr, out: &mut Vec<Quad>, seq: &mut usize) -> Term {
    match p {
        PathExpr::Predicate(n) => Term::NamedNode(n.clone()),
        PathExpr::Inverse(i) => wrap_path(sh("inversePath"), i, out, seq),
        PathExpr::ZeroOrMore(i) => wrap_path(sh("zeroOrMorePath"), i, out, seq),
        PathExpr::OneOrMore(i) => wrap_path(sh("oneOrMorePath"), i, out, seq),
        PathExpr::ZeroOrOne(i) => wrap_path(sh("zeroOrOnePath"), i, out, seq),
        PathExpr::Alternative(alts) => {
            let b = fresh_bnode(seq);
            let list = list_to_term(alts, out, seq);
            out.push(Quad::triple(b.clone(), sh("alternativePath"), list));
            b
        }
        PathExpr::Sequence(steps) => list_to_term(steps, out, seq),
    }
}

fn fresh_bnode(seq: &mut usize) -> Term {
    let t = Term::BlankNode(format!("_:p{seq}"));
    *seq += 1;
    t
}

fn wrap_path(pred: NamedNode, inner: &PathExpr, out: &mut Vec<Quad>, seq: &mut usize) -> Term {
    let b = fresh_bnode(seq);
    let it = path_to_term(inner, out, seq);
    out.push(Quad::triple(b.clone(), pred, it));
    b
}

/// PathExpr 切片 → RDF 列表 bnode 链（rdf:first/rest）
fn list_to_term(items: &[PathExpr], out: &mut Vec<Quad>, seq: &mut usize) -> Term {
    let mut head = Term::NamedNode(rdf_nn("nil"));
    for item in items.iter().rev() {
        let node = fresh_bnode(seq);
        let first = path_to_term(item, out, seq);
        out.push(Quad::triple(node.clone(), rdf_nn("first"), first));
        out.push(Quad::triple(node.clone(), rdf_nn("rest"), head));
        head = node;
    }
    head
}

/// Term → sparql-results+json 绑定单元
fn term_json(t: &Term) -> serde_json::Value {
    use serde_json::json;
    match t {
        Term::NamedNode(n) => json!({"type":"uri","value":n.0}),
        Term::BlankNode(b) => json!({"type":"bnode","value":b}),
        Term::Literal(l) => {
            if let Some(lang) = &l.lang {
                json!({"type":"literal","value":l.lexical,"xml:lang":lang})
            } else if let Some(dt) = &l.datatype {
                json!({"type":"literal","value":l.lexical,"datatype":dt.0})
            } else {
                json!({"type":"literal","value":l.lexical})
            }
        }
        Term::Triple(_) => json!({"type":"literal","value":"triple-term"}),
    }
}
