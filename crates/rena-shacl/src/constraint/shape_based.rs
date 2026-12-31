//! shape_based 族：node/qualifiedValueShape（递归校验；qualified disjoint 计数，ADR-F4）
//! + reifierShape（SHACL 1.2 语句注解面，批 R T2，ADR-R4③）

use super::{Constraint, ConstraintInput};
use crate::engine::{conforms_to, EvalCx};
use crate::report::ValidationResult;
use crate::shape::property_shape::PathExpr;
use crate::shape::{rdf_nn, sh};
use rena_rdf::term::Term;
use rena_rdf::triple_term::TripleTerm;

/// shape_based 族求值
pub(crate) fn eval(
    c: &Constraint,
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    let mut out = Vec::new();
    match c {
        Constraint::Node(target) => {
            for v in input.value_nodes {
                if !conforms_to(v, target, None, cx) {
                    // 嵌套形状违例不进报告；组件级违例归当前形状（node-001 实证）
                    out.push(ValidationResult::for_shape(
                        input.shape,
                        input.focus,
                        Some(v.clone()),
                        sh("NodeConstraintComponent"),
                    ));
                }
            }
        }
        Constraint::QualifiedValueShape {
            shape,
            min,
            max,
            disjoint,
        } => {
            // qualified 计数：符合 qualifiedValueShape 的 value node 数（与普通 min/maxCount 独立）
            let mut count = 0u32;
            for v in input.value_nodes {
                if !conforms_to(v, shape, None, cx) {
                    continue;
                }
                // disjoint=true：同时符合兄弟 qualified 形状的值对各方均不计数
                // （qualifiedMinCountDisjoint-001/qualifiedValueShapesDisjoint-001 实证）
                if *disjoint && matches_sibling_qualified(v, input, cx) {
                    continue;
                }
                count += 1;
            }
            if let Some(min) = min {
                if count < *min {
                    out.push(ValidationResult::for_shape(
                        input.shape,
                        input.focus,
                        None,
                        sh("QualifiedMinCountConstraintComponent"),
                    ));
                }
            }
            if let Some(max) = max {
                if count > *max {
                    out.push(ValidationResult::for_shape(
                        input.shape,
                        input.focus,
                        None,
                        sh("QualifiedMaxCountConstraintComponent"),
                    ));
                }
            }
        }
        Constraint::ReifierShape {
            shape: target,
            reification_required,
        } => {
            eval_reifier_shape(target, *reification_required, input, cx, &mut out);
        }
        Constraint::SomeValue(target) => {
            // SHACL 1.2（批 R T5，ADR-R6）：≥1 值节点 conform 内嵌形状，否则一条
            // 违例（无 sh:value——集合级判定，someValue-001 实证）
            if !input
                .value_nodes
                .iter()
                .any(|v| conforms_to(v, target, None, cx))
            {
                out.push(ValidationResult::for_shape(
                    input.shape,
                    input.focus,
                    None,
                    sh("SomeValueConstraintComponent"),
                ));
            }
        }
        _ => unreachable!("shape_based 分派臂之外的组件"),
    }
    out
}

/// sh:reifierShape 求值（批 R T2，ADR-R4③）：值三元组 (focus, path 谓语, value) 的每个
/// 数据图 reifier 节点（经 rdf:reifies 反查）须 conform 内嵌形状，逐失败 reifier 一条
/// 违例（value=值节点）；sh:reificationRequired true 且值三元组无 reifier → 值违例。
/// reifierShape-001/002 实证。
fn eval_reifier_shape(
    target: &Term,
    reification_required: bool,
    input: &ConstraintInput,
    cx: &mut EvalCx,
    out: &mut Vec<ValidationResult>,
) {
    // 值三元组 (focus, 谓语, value) 仅在谓语 path 属性形状上有定义；复合 path/节点
    // 形状无值三元组语义——WARN + 跳过（套件无用例背书，ADR-R4③ 最小面）
    let Some(PathExpr::Predicate(pred)) = &input.shape.path else {
        cx.warnings
            .push("sh:reifierShape 仅在谓语 path 属性形状上有值三元组语义，跳过（WARN）".into());
        return;
    };
    let reifies = rdf_nn("reifies");
    for v in input.value_nodes {
        let value_triple = Term::Triple(std::sync::Arc::new(TripleTerm::new(
            input.focus.clone(),
            pred.clone(),
            v.clone(),
        )));
        let reifiers: Vec<Term> = cx
            .data
            .quads(None, Some(&reifies), Some(&value_triple))
            .map(|q| q.s)
            .collect();
        if reifiers.is_empty() {
            if reification_required {
                out.push(ValidationResult::for_shape(
                    input.shape,
                    input.focus,
                    Some(v.clone()),
                    sh("ReifierShapeConstraintComponent"),
                ));
            }
            continue;
        }
        for r in reifiers {
            // reifier 节点按普通节点校验内嵌形状（嵌套违例不进报告，conforms 信号消费——
            // node-001 同口径）
            if !conforms_to(&r, target, None, cx) {
                out.push(ValidationResult::for_shape(
                    input.shape,
                    input.focus,
                    Some(v.clone()),
                    sh("ReifierShapeConstraintComponent"),
                ));
            }
        }
    }
}

/// disjoint 判定：value 是否也符合父形状下其他 property shape 的 qualifiedValueShape
fn matches_sibling_qualified(
    v: &rena_rdf::term::Term,
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> bool {
    let Some(parent) = input.parent else {
        return false;
    };
    for sib_id in &parent.property_shapes {
        if sib_id == &input.shape.id {
            continue;
        }
        let Some(sib) = cx.shapes.get(sib_id) else {
            continue;
        };
        for sc in &sib.constraints {
            if let Constraint::QualifiedValueShape { shape: sib_qs, .. } = sc {
                if conforms_to(v, sib_qs, None, cx) {
                    return true;
                }
            }
        }
    }
    false
}
