//! P0 兼容 BGP 执行器（批 D T3：Bindings=HashMap<String,Term>，宾语变量下推清偿 P0 简化点①；
//! 批 D T4 起移入 `exec::legacy`，为 rena-fuseki/rena 保留 AST 直连嵌套循环路径）
//!
//! 索引下推（功能详细设计 §3.2）：join 把已绑定变量的值以 `Term` 原样下推为
//! `Graph::quads(s, p, o)` 过滤条件，而非一律 None 全扫描：
//! - 谓语恒为具名 IRI（变量谓语/属性路径此处拒绝，Path 执行是批 D T6）→ 恒下推；
//! - 主语位：常量 IRI/bnode 或已绑定变量 → 以 `Term` 下推；字面量主语非法不下推；
//! - 宾语位：常量 IRI/字面量（含 datatype/lang）或已绑定变量 → 以 `Term` 精确下推
//!   （P0 因 Bindings 值为 String 无类型信息不下推，本批 Bindings 携带 Term 后清偿）。
//!
//! 新执行路径（Algebra→物理计划→执行，含 join 算法选择）见 `exec::physical` / `exec::join`。

use crate::ast::{PredicatePat, SelectQuery, TermPat};
use crate::error::QueryError;
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_storage::{Dataset, Graph};
use std::collections::HashMap;

/// 一行绑定：变量名 → Term（携带类型，清偿 P0 简化点①）
pub type Bindings = HashMap<String, Term>;

pub fn execute_select<D: Dataset>(ds: &D, q: &SelectQuery) -> Result<Vec<Bindings>, QueryError> {
    let g = ds
        .default_graph()
        .map_err(|e| QueryError::Eval(e.to_string()))?;
    let mut rows: Vec<Bindings> = vec![HashMap::new()];
    for pat in &q.bgp {
        // 谓语升级为 PredicatePat；Path 执行是批 D T6，此处拒绝不 panic
        let p_filter = match &pat.p {
            PredicatePat::Iri(i) => NamedNode::new(i.clone()),
            PredicatePat::Path(_) => {
                return Err(QueryError::Unsupported(
                    "property path not supported in P0 executor (batch D T6)".into(),
                ))
            }
        };
        let mut next = Vec::new();
        for row in &rows {
            let s_filter = subject_filter(&pat.s, Some(row));
            // 宾语变量已绑定 → Term 原样下推（清偿简化点①）
            let o_filter = object_filter(&pat.o, Some(row));
            for quad in g.quads(s_filter.as_ref(), Some(&p_filter), o_filter.as_ref()) {
                let mut r = row.clone();
                if !bind(&pat.s, &quad.s, &mut r) {
                    continue;
                }
                if !bind(&pat.o, &quad.o, &mut r) {
                    continue;
                }
                next.push(r);
            }
        }
        rows = next;
    }
    Ok(rows)
}

/// 主语位过滤下推：常量 IRI/bnode 或已绑定变量（字面量主语非法、不下推、匹配阶段自然落空）
pub(crate) fn subject_filter(pat: &TermPat, row: Option<&Bindings>) -> Option<Term> {
    match pat {
        TermPat::Iri(i) => Some(Term::NamedNode(NamedNode::new(i.clone()))),
        TermPat::Var(v) => row
            .and_then(|r| r.get(v).cloned())
            .filter(|t| !crate::exec::physical::term_has_lang(t)),
        // 已知偏差：`_:b` 按常量匹配是 v1 简化（SPARQL 1.1 规定 BlankNode 模式应为匿名变量，
        // 同标签复现起 join 变量作用）。因存储 bnode 标签与查询标签分属不同作用域，常量匹配
        // 几乎恒返回空。根治在 T4 执行器重写（BlankNode 模式映射 fresh var 参与 join）。
        TermPat::BlankNode(b) => Some(Term::BlankNode(b.clone())),
        // 字面量主语非法，不下推由 bind 兜底
        TermPat::Literal(..) => None,
        // 批 Q1：ground triple term 可下推（成员须主语合法位——iri/bnode/triple term）；
        // Reified 不下推（translate 脱糖位处理）
        TermPat::TripleTerm(tt) => {
            let term = Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
                subject_filter(&tt.s, None)?,
                match &tt.p {
                    TermPat::Iri(i) => NamedNode::new(i.clone()),
                    _ => return None,
                },
                object_filter(&tt.o, None)?,
            )));
            if crate::exec::physical::term_has_lang(&term) {
                None
            } else {
                Some(term)
            }
        }
        TermPat::Reified(_) => None,
    }
}

/// 宾语位过滤下推：常量 IRI/字面量（含 datatype/lang）或已绑定变量，Term 精确下推
///（P0 因 Bindings 值为 String 无类型信息，变量不下推；本批 Bindings 携带 Term 后清偿简化点①）
pub(crate) fn object_filter(pat: &TermPat, row: Option<&Bindings>) -> Option<Term> {
    match pat {
        TermPat::Iri(i) => Some(Term::NamedNode(NamedNode::new(i.clone()))),
        TermPat::Var(v) => row
            .and_then(|r| r.get(v).cloned())
            .filter(|t| !crate::exec::physical::term_has_lang(t)),
        TermPat::Literal(lex, dt, lang, dir) => {
            if lang.is_some() {
                None
            } else {
                Some(Term::Literal(Literal {
                    lexical: lex.clone(),
                    datatype: dt.clone(),
                    lang: None,
                    dir: *dir,
                }))
            }
        }
        // 已知偏差：`_:b` 按常量匹配是 v1 简化（SPARQL 1.1 规定 BlankNode 模式应为匿名变量，
        // 同标签复现起 join 变量作用）。因存储 bnode 标签与查询标签分属不同作用域，常量匹配
        // 几乎恒返回空。根治在 T4 执行器重写（BlankNode 模式映射 fresh var 参与 join）。
        TermPat::BlankNode(b) => Some(Term::BlankNode(b.clone())),
        // 批 Q1：ground triple term 可下推（object 位成员可字面量——object_filter 递归）
        TermPat::TripleTerm(tt) => {
            let term = Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
                subject_filter(&tt.s, None)?,
                match &tt.p {
                    TermPat::Iri(i) => NamedNode::new(i.clone()),
                    _ => return None,
                },
                object_filter(&tt.o, None)?,
            )));
            if crate::exec::physical::term_has_lang(&term) {
                None
            } else {
                Some(term)
            }
        }
        TermPat::Reified(_) => None,
    }
}

/// 绑定/一致性检查：变量已绑定则要求 Term 相等（join 核心），未绑定则写入；
/// 常量项校验与 Term 相等（防御性，正常已被过滤下推覆盖）
fn bind(pat: &TermPat, t: &Term, row: &mut Bindings) -> bool {
    match pat {
        TermPat::Var(v) => match row.get(v) {
            Some(existing) => crate::exec::physical::term_same_term(existing, t),
            None => {
                row.insert(v.clone(), t.clone());
                true
            }
        },
        TermPat::Iri(i) => matches!(t, Term::NamedNode(n) if n.0 == *i),
        TermPat::Literal(lex, dt, lang, dir) => {
            matches!(t, Term::Literal(l) if crate::exec::physical::pat_literal_eq(lex, dt, lang, *dir, l))
        }
        // 批 Q1（ADR-Q2）：triple term 结构递归匹配（成员复用本函数）
        TermPat::TripleTerm(tt) => match t {
            Term::Triple(inner) => {
                let p_term = Term::NamedNode(NamedNode::new(inner.p.0.as_str()));
                bind(&tt.s, inner.s(), row)
                    && bind(&tt.p, &p_term, row)
                    && bind(&tt.o, inner.o(), row)
            }
            _ => false,
        },
        // Reified 经 translate 脱糖（批 Q1 T3）——匹配位不应出现（防御 false）
        TermPat::Reified(_) => false,
        // 已知偏差：`_:b` 按常量匹配是 v1 简化（SPARQL 1.1 规定 BlankNode 模式应为匿名变量，
        // 同标签复现起 join 变量作用）。因存储 bnode 标签与查询标签分属不同作用域，常量匹配
        // 几乎恒返回空。根治在 T4 执行器重写（BlankNode 模式映射 fresh var 参与 join）。
        TermPat::BlankNode(b) => matches!(t, Term::BlankNode(x) if x == b),
    }
}
