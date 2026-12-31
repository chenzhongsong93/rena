//! logical 族：and/or/not/xone（详设 §3.3.6 短路求值；嵌套违例不进报告，只消费 conforms 信号）

use super::{Constraint, ConstraintInput};
use crate::engine::{conforms_to, EvalCx};
use crate::report::ValidationResult;

/// logical 族求值（每个不符合的 value node 一条组件级违例）
pub(crate) fn eval(
    c: &Constraint,
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    let mut out = Vec::new();
    for v in input.value_nodes {
        let ok = match c {
            Constraint::And(members) => members.iter().all(|m| conforms_to(v, m, None, cx)),
            Constraint::Or(members) => members.iter().any(|m| conforms_to(v, m, None, cx)),
            Constraint::Not(member) => !conforms_to(v, member, None, cx),
            Constraint::Xone(members) => {
                // 恰一；重复成员不去重（xone-duplicate 实证：符合两次计数 2 → 违例）
                members
                    .iter()
                    .filter(|m| conforms_to(v, m, None, cx))
                    .count()
                    == 1
            }
            _ => unreachable!("logical 分派臂之外的组件"),
        };
        if !ok {
            out.push(ValidationResult::for_shape(
                input.shape,
                input.focus,
                Some(v.clone()),
                c.component(),
            ));
        }
    }
    out
}
