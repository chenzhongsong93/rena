//! list 族（SHACL 1.2，批 R T5，ADR-R6）：minListLength/maxListLength/memberShape/
//! uniqueMembers——值节点须为数据图良构 RDF 表（rdf:first/rest 单值链 + rdf:nil
//! 终止 + 无环；非表/畸形/成环 = 违例，min/maxListLength-001、memberShape-001
//! list3~list9、uniqueMembers-001 notAList 实证）

use super::{Constraint, ConstraintInput};
use crate::engine::{validate_against_shape, EvalCx};
use crate::report::ValidationResult;
use crate::shape::{rdf_nn, sh, term_key};
use rena_rdf::term::Term;
use rena_storage::ReadOnlySnapshot;
use std::collections::HashSet;

/// 数据图 RDF 列表良构展开：Some(成员表)（rdf:nil → 空表）；非表/畸形/成环 → None
pub(crate) fn data_list_members(data: &dyn ReadOnlySnapshot, head: &Term) -> Option<Vec<Term>> {
    let nil = Term::NamedNode(rdf_nn("nil"));
    let first = rdf_nn("first");
    let rest = rdf_nn("rest");
    let mut out = Vec::new();
    let mut cur = head.clone();
    let mut visited: HashSet<String> = HashSet::new();
    loop {
        if cur == nil {
            return Some(out);
        }
        // 成环 → 畸形（memberShape-001 list9/list10 互环锚）
        if !visited.insert(term_key(&cur)) {
            return None;
        }
        let firsts: Vec<Term> = data
            .quads(Some(&cur), Some(&first), None)
            .map(|q| q.o)
            .collect();
        let rests: Vec<Term> = data
            .quads(Some(&cur), Some(&rest), None)
            .map(|q| q.o)
            .collect();
        // first/rest 须各唯一（无结构节点/多 first/缺 rest 均畸形——
        // memberShape-001 list3/list4/list7/list8 锚）
        if firsts.len() != 1 || rests.len() != 1 {
            return None;
        }
        out.push(firsts.into_iter().next().expect("len==1 已检"));
        cur = rests.into_iter().next().expect("len==1 已检");
    }
}

/// list 族求值分派
pub(crate) fn eval(
    c: &Constraint,
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    let mut out: Vec<ValidationResult> = Vec::new();
    match c {
        Constraint::MinListLength(min) => {
            for v in input.value_nodes {
                match data_list_members(cx.data, v) {
                    Some(m) if m.len() >= *min as usize => {}
                    // 非表/畸形/长度不足 → 违例（value=节点本身；minListLength-001 实证）
                    _ => out.push(ValidationResult::for_shape(
                        input.shape,
                        input.focus,
                        Some(v.clone()),
                        sh("MinListLengthConstraintComponent"),
                    )),
                }
            }
        }
        Constraint::MaxListLength(max) => {
            for v in input.value_nodes {
                match data_list_members(cx.data, v) {
                    Some(m) if m.len() <= *max as usize => {}
                    _ => out.push(ValidationResult::for_shape(
                        input.shape,
                        input.focus,
                        Some(v.clone()),
                        sh("MaxListLengthConstraintComponent"),
                    )),
                }
            }
        }
        Constraint::UniqueMembers(true) => {
            for v in input.value_nodes {
                let Some(members) = data_list_members(cx.data, v) else {
                    // 非表 → 违例无 detail（uniqueMembers-001 notAList 锚）
                    out.push(ValidationResult::for_shape(
                        input.shape,
                        input.focus,
                        Some(v.clone()),
                        sh("UniqueMembersConstraintComponent"),
                    ));
                    continue;
                };
                // 重复成员（term 相等）逐值一 detail（uniqueMembers-001 期望报告实证）
                let mut seen: Vec<&Term> = Vec::new();
                let mut dups: Vec<Term> = Vec::new();
                for m in &members {
                    if seen.contains(&m) {
                        if !dups.contains(m) {
                            dups.push(m.clone());
                        }
                    } else {
                        seen.push(m);
                    }
                }
                if !dups.is_empty() {
                    let mut r = ValidationResult::for_shape(
                        input.shape,
                        input.focus,
                        Some(v.clone()),
                        sh("UniqueMembersConstraintComponent"),
                    );
                    r.detail = dups
                        .iter()
                        .map(|d| {
                            ValidationResult::for_shape(
                                input.shape,
                                input.focus,
                                Some(d.clone()),
                                sh("UniqueMembersConstraintComponent"),
                            )
                        })
                        .collect();
                    out.push(r);
                }
            }
        }
        Constraint::MemberShape(shape_term) => {
            for v in input.value_nodes {
                let Some(members) = data_list_members(cx.data, v) else {
                    // 非表/畸形/成环 → 违例无 detail（memberShape-001 list3/4/6/7/9 锚）
                    out.push(ValidationResult::for_shape(
                        input.shape,
                        input.focus,
                        Some(v.clone()),
                        sh("MemberShapeConstraintComponent"),
                    ));
                    continue;
                };
                // 成员逐个对 memberShape 完整求值，内层违例收为 sh:detail
                // （memberShape-001 期望报告实证；record=false 丢弃型求值不累计
                // has_violation——父违例自身入报告时才累计，Important1 同口径）
                let mut details: Vec<ValidationResult> = Vec::new();
                if let Some(ms) = cx.shapes.get(shape_term) {
                    // deactivated 内嵌形状视同 conforms（spec §2.1.5，M6 同口径）
                    if !ms.deactivated {
                        for m in &members {
                            let mut tmp: Vec<ValidationResult> = Vec::new();
                            if validate_against_shape(m, ms, Some(input.shape), cx, &mut tmp, false)
                            {
                                details.extend(tmp);
                            }
                        }
                    }
                } else {
                    cx.warnings.push(format!(
                        "sh:memberShape 引用形状未解析（WARN）: {}",
                        term_key(shape_term)
                    ));
                }
                if !details.is_empty() {
                    let mut r = ValidationResult::for_shape(
                        input.shape,
                        input.focus,
                        Some(v.clone()),
                        sh("MemberShapeConstraintComponent"),
                    );
                    r.detail = details;
                    out.push(r);
                }
            }
        }
        _ => unreachable!("list 族分派臂之外的组件（eval_constraint 分派不变量）"),
    }
    out
}
