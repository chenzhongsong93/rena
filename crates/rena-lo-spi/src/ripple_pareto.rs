//! `OP6` 风洞推演可配置多目标帕累托偏好与红线脱敏常量（`BUG-LO-03/06`）。

use crate::{lo_bad_req, LoResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const LO_SH_VIOLATION: &str = "http://www.w3.org/ns/shacl#Violation";
pub const LO_REDACTED_IRI: &str = "urn:rena:lo:redacted";
pub const LO_REDACTED_SHAPE_IRI: &str = "urn:rena:lo:redacted-constraint";

/// 目标带宽计算口径（默认总值 `Total`，可选变化量 `Delta`）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParetoMetricBasis {
    #[default]
    Total,
    Delta,
}

/// 单个帕累托优化维度的方向声明
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "direction", rename_all = "snake_case")]
pub enum ParetoObjective {
    Maximize,
    Minimize,
    TargetBand {
        min: f64,
        max: f64,
        #[serde(default)]
        basis: ParetoMetricBasis,
    },
}

/// 调用方可配置的帕累托偏好向量（缺省全空时不替业务钦定全维最大化）
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ParetoPreferenceSpec {
    #[serde(default)]
    pub dimensions: BTreeMap<String, ParetoObjective>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epistemic_gap: Option<ParetoObjective>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub convergence: Option<ParetoObjective>,
}

impl ParetoPreferenceSpec {
    pub fn is_empty(&self) -> bool {
        self.dimensions.is_empty() && self.epistemic_gap.is_none() && self.convergence.is_none()
    }
}

/// 帕累托前沿求值模式
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParetoEvaluationMode {
    #[default]
    UnrankedFeasible,
    PreferenceGuided,
}

pub fn validate_pareto_preferences(spec: &ParetoPreferenceSpec) -> LoResult<()> {
    let check = |obj: &ParetoObjective, ptr: &str| -> LoResult<()> {
        if let ParetoObjective::TargetBand { min, max, .. } = obj {
            if !min.is_finite() || !max.is_finite() || min > max {
                return Err(lo_bad_req(
                    ptr,
                    "invalid_target_band",
                    format!("target_band requires finite min <= max, got [{min}, {max}]"),
                    "finite min <= max",
                ));
            }
        }
        Ok(())
    };
    for (dim, obj) in &spec.dimensions {
        let esc = dim.replace('~', "~0").replace('/', "~1");
        check(obj, &format!("/preferences/dimensions/{esc}"))?;
    }
    for (ptr, slot) in [
        ("/preferences/epistemic_gap", &spec.epistemic_gap),
        ("/preferences/convergence", &spec.convergence),
    ] {
        if let Some(obj) = slot {
            check(obj, ptr)?;
        }
    }
    Ok(())
}

pub fn basis_objective_score(total: f64, delta: f64, obj: &ParetoObjective) -> f64 {
    let v = if matches!(
        obj,
        ParetoObjective::TargetBand {
            basis: ParetoMetricBasis::Total,
            ..
        }
    ) {
        total
    } else {
        delta
    };
    match obj {
        ParetoObjective::Maximize => v,
        ParetoObjective::Minimize => -v,
        ParetoObjective::TargetBand { min, max, .. } => {
            if v < *min {
                v - min
            } else if v > *max {
                max - v
            } else {
                0.0
            }
        }
    }
}

pub fn pareto_dominates(b: &[f64], a: &[f64]) -> bool {
    let mut better = false;
    for (&sb, &sa) in b.iter().zip(a.iter()) {
        if sb + 1e-9 < sa {
            return false;
        }
        if sb > sa + 1e-9 {
            better = true;
        }
    }
    better
}
