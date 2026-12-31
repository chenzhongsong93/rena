//! value 族：class/datatype/nodeKind/hasValue/in + property-pair 族
//! equals/disjoint/lessThan/lessThanOrEquals（详设模块树未列，套件实证为 Core，ADR-F4）

use super::range::{compare_terms, is_ill_typed};
use super::{Constraint, ConstraintInput};
use crate::engine::{eval_path_cx, subclass_closure, EvalCx};
use crate::report::ValidationResult;
use crate::shape::property_shape::PathExpr;
use crate::shape::{rdf_nn, term_key, xsd_nn};
use rena_rdf::term::{NamedNode, Term};
use std::cmp::Ordering;
use std::collections::HashSet;

/// value 族求值分派
pub(crate) fn eval(
    c: &Constraint,
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    let mut out: Vec<ValidationResult> = Vec::new();
    let mut viol = |input: &ConstraintInput, value: Option<Term>, c: &Constraint| {
        out.push(ValidationResult::for_shape(
            input.shape,
            input.focus,
            value,
            c.component(),
        ));
    };
    match c {
        Constraint::Class(classes) => {
            // 批 R T6（ADR-R8）：Vec 并集——命中任一成员即合规（class-002 实证）
            for v in input.value_nodes {
                if !classes.iter().any(|cl| is_instance(cx, v, cl)) {
                    viol(input, Some(v.clone()), c);
                }
            }
        }
        Constraint::Datatype(dts) => {
            for v in input.value_nodes {
                if !dts.iter().any(|dt| datatype_matches(v, dt)) {
                    viol(input, Some(v.clone()), c);
                }
            }
        }
        Constraint::NodeKind(nks) => {
            for v in input.value_nodes {
                if !nks.iter().any(|nk| node_kind_matches(v, *nk)) {
                    viol(input, Some(v.clone()), c);
                }
            }
        }
        Constraint::HasValue(expected) => {
            if !input.value_nodes.iter().any(|v| v == expected) {
                viol(input, Some(expected.clone()), c);
            }
        }
        Constraint::In(allowed) => {
            for v in input.value_nodes {
                if !allowed.contains(v) {
                    viol(input, Some(v.clone()), c);
                }
            }
        }
        Constraint::Equals(path) => {
            // spec §4.5.1 + equals-001 实证：双向差集逐成员各产一条违例
            // （value=该成员），非集合级一条 value=None（评审 I3）；
            // 批 R T6（ADR-R8）：参数泛化 PathExpr——sequence path 求值集比对
            // （equals-002 实证）
            let mine: HashSet<String> = input.value_nodes.iter().map(term_key).collect();
            let other_vals = eval_path_cx(cx, input.focus, path);
            let other: HashSet<String> = other_vals.iter().map(term_key).collect();
            for v in input.value_nodes {
                if !other.contains(&term_key(v)) {
                    viol(input, Some(v.clone()), c); // path 侧多出成员
                }
            }
            for w in &other_vals {
                if !mine.contains(&term_key(w)) {
                    viol(input, Some(w.clone()), c); // 兄弟侧多出成员
                }
            }
        }
        Constraint::Disjoint(path) => {
            // 批 R T6（ADR-R8）：PathExpr sequence（disjoint-002 实证）
            let other: HashSet<String> = eval_path_cx(cx, input.focus, path)
                .iter()
                .map(term_key)
                .collect();
            for v in input.value_nodes {
                if other.contains(&term_key(v)) {
                    viol(input, Some(v.clone()), c);
                }
            }
        }
        Constraint::LessThan(path) | Constraint::LessThanOrEquals(path) => {
            // 批 R T6（ADR-R8）：PathExpr sequence（lessThan-003 实证）
            let or_eq = matches!(c, Constraint::LessThanOrEquals(_));
            let siblings = eval_path_cx(cx, input.focus, path);
            for v in input.value_nodes {
                for w in &siblings {
                    match compare_terms(v, w) {
                        Some(ord) => {
                            // lessThan-001 实证：可比较且关系不成立 → 违例（value=v）
                            let ok = if or_eq {
                                ord != Ordering::Greater
                            } else {
                                ord == Ordering::Less
                            };
                            if !ok {
                                viol(input, Some(v.clone()), c);
                            }
                        }
                        // 不可比较（非字面量/ill-typed/跨族/时区 indeterminate）
                        // → 该对产违例，非跳过（spec §4.5.3，lessThan-002 背书，C2）
                        None => viol(input, Some(v.clone()), c),
                    }
                }
            }
        }
        Constraint::SubsetOf(props) => {
            // SHACL 1.2（批 R T5，ADR-R6）：值集 ⊆ focus 上 props 依序 sequence path
            // 的求值集（单属性 = 谓语 path；subsetOf-001/002 实证）
            let path = if props.len() == 1 {
                PathExpr::Predicate(props[0].clone())
            } else {
                PathExpr::Sequence(
                    props
                        .iter()
                        .map(|p| PathExpr::Predicate(p.clone()))
                        .collect(),
                )
            };
            let allowed: HashSet<String> = eval_path_cx(cx, input.focus, &path)
                .iter()
                .map(term_key)
                .collect();
            for v in input.value_nodes {
                if !allowed.contains(&term_key(v)) {
                    viol(input, Some(v.clone()), c);
                }
            }
        }
        Constraint::RootClass(roots) => {
            // SHACL 1.2（批 R T5，ADR-R6）：值（类节点）∈ 任一 root 的 subClassOf 闭包
            // （自反含 root 自身；字面量必违例——rootClass-001 列表形态实证）
            let closures: Vec<HashSet<String>> = roots
                .iter()
                .map(|root| subclass_closure(cx.data, &Term::NamedNode(root.clone())))
                .collect();
            for v in input.value_nodes {
                let vk = term_key(v);
                if matches!(v, Term::Literal(_)) || !closures.iter().any(|c| c.contains(&vk)) {
                    viol(input, Some(v.clone()), c);
                }
            }
        }
        Constraint::UniqueValuesFor(props) => {
            // SHACL 1.2（批 R T5，ADR-R6）：跨 focus 全局唯一——(focus, props 值元组)
            // 复合键与形状 target 任一节点重复即产一条违例（含经 sh:node 进入的非 target
            // 节点——uniqueValuesFor-006 实证）
            if crate::engine::unique_values_for_violates(cx, input.shape, props, input.focus) {
                viol(input, None, c);
            }
        }
        _ => unreachable!("value 族分派臂之外的组件（eval_constraint 分派不变量）"),
    }
    out
}

/// 实例判定：value 的 rdf:type 经 subClassOf 闭包（含自反）命中 class（ADR-F5；字面量必非实例）
fn is_instance(cx: &EvalCx, v: &Term, class: &NamedNode) -> bool {
    if matches!(v, Term::Literal(_)) {
        return false;
    }
    let closure = subclass_closure(cx.data, &Term::NamedNode(class.clone()));
    cx.data
        .quads(Some(v), Some(&rdf_nn("type")), None)
        .any(|q| closure.contains(&term_key(&q.o)))
}

/// datatype 判定：简单字面量按 xsd:string、语言字面量按 rdf:langString；
/// ill-typed 判违例（datatype-ill-formed 实证，详设 §3.3.10）
fn datatype_matches(v: &Term, dt: &NamedNode) -> bool {
    match v {
        Term::Literal(l) => {
            let actual = if l.lang.is_some() {
                rdf_nn("langString").0
            } else {
                l.datatype
                    .as_ref()
                    .map(|d| d.0.clone())
                    .unwrap_or_else(|| xsd_nn("string").0)
            };
            actual == dt.0 && !is_ill_typed(l)
        }
        _ => false,
    }
}

/// nodeKind 六枚举判定
fn node_kind_matches(v: &Term, nk: super::NodeKind) -> bool {
    use super::NodeKind::*;
    match nk {
        Iri => matches!(v, Term::NamedNode(_)),
        BlankNode => matches!(v, Term::BlankNode(_)),
        Literal => matches!(v, Term::Literal(_)),
        BlankNodeOrIri => matches!(v, Term::BlankNode(_) | Term::NamedNode(_)),
        BlankNodeOrLiteral => matches!(v, Term::BlankNode(_) | Term::Literal(_)),
        IriOrLiteral => matches!(v, Term::NamedNode(_) | Term::Literal(_)),
        TripleTerm => matches!(v, Term::Triple(_)),
    }
}
