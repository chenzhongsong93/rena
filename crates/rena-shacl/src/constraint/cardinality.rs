//! cardinality：minCount/maxCount（qualified 计数在 shape_based——独立计数，详设 §3.3.10）
//!
//! T2 先行落地（T3 代码块逐字同文）：T2 的 engine_named_graph_view 测试以
//! sh:minCount 2 断言违例，骨架臂零违例无法满足该断言，故 cardinality 臂
//! 在 T2 接通；T3 整臂替换分派段时本文件无需改动。

use super::{Constraint, ConstraintInput};
use crate::report::ValidationResult;

/// min/maxCount 求值（违例无单值语义，value=None）
pub(crate) fn eval(c: &Constraint, input: &ConstraintInput) -> Vec<ValidationResult> {
    let n = input.value_nodes.len() as u32;
    let bad = match c {
        Constraint::MinCount(min) => n < *min,
        Constraint::MaxCount(max) => n > *max,
        _ => unreachable!("cardinality 分派臂之外的组件"),
    };
    if bad {
        return vec![ValidationResult::for_shape(
            input.shape,
            input.focus,
            None,
            c.component(),
        )];
    }
    Vec::new()
}
