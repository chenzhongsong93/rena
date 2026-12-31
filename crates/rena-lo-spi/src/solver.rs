//! 确定性求解器自描述能力发现契约（WP-2 `#217`, `#58`）。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SolverDomainKind {
    DiscreteEvent,
    ContinuousOde,
    HybridConstraintMus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SolverDeterminismGrade {
    /// 纯同步位级/平台级确定性（无随机数、无 `HashMap`、使用 `det_math`）。
    BitExactDeterministic,
    /// 浮点容差有界确定性（声明 `abs_tol / rel_tol`）。
    ToleranceBoundedDeterministic,
}

/// 求解器自描述能力清单（`GET /lo/solvers` 权威响应项）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SolverDescriptor {
    pub solver_id: String,
    pub display_name: String,
    pub version: String,
    pub domain: SolverDomainKind,
    pub determinism: SolverDeterminismGrade,
    pub supports_zero_crossing: bool,
    pub supports_erlang_delay_up_to_order: u8,
    pub supports_dimensional_check: bool,
    pub requires_unit_closure: bool,
    pub supports_c2_envelope_split: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_rel_tol: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_abs_tol: Option<f64>,
    pub hard_max_substeps: usize,
    pub hard_max_branches: usize,
    pub summary: String,
}
