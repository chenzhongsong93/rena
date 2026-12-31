//! Super-Dense 混合逻辑时刻 `(tick, sim_time)` 与可取消离散事件契约（WP-2 `#217`, `#59`, `#61`）。

use crate::lo_contract::JsonTerm;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;

/// Super-Dense 混合逻辑时刻：`(tick, sim_time) ∈ ℕ × ℝ>=0`（`tick === cursor`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridTime {
    pub tick: u64,
    pub sim_time: f64,
    pub time_unit: String,
}

impl HybridTime {
    pub fn genesis(time_unit: impl Into<String>) -> Self {
        Self {
            tick: 0,
            sim_time: 0.0,
            time_unit: time_unit.into(),
        }
    }

    /// 校验有限非负并将 `-0.0` 规范化为 `+0.0`。
    pub fn validate_and_normalize(&mut self) -> Result<(), String> {
        if !self.sim_time.is_finite() || self.sim_time < 0.0 {
            return Err(format!(
                "sim_time must be finite >= 0.0, got {}",
                self.sim_time
            ));
        }
        if self.sim_time == 0.0 {
            self.sim_time = 0.0_f64.copysign(1.0);
        }
        if self.time_unit.trim().is_empty() {
            return Err("time_unit must be non-empty".into());
        }
        Ok(())
    }

    /// Super-Dense 全序比较（要求同 `time_unit`，先比 `sim_time`，相等比 `tick`）。
    pub fn cmp_super_dense(&self, other: &Self) -> Result<Ordering, String> {
        if self.time_unit != other.time_unit {
            return Err(format!(
                "cannot compare HybridTime across incompatible units '{}' and '{}'",
                self.time_unit, other.time_unit
            ));
        }
        match self.sim_time.partial_cmp(&other.sim_time) {
            Some(Ordering::Equal) => Ok(self.tick.cmp(&other.tick)),
            Some(ord) => Ok(ord),
            None => Err("non-finite sim_time encountered in HybridTime comparison".into()),
        }
    }
}

/// 同刻并发离散事件决胜策略。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum HybridTieBreakPolicy {
    /// 按 `(priority DESC, phase_rank ASC, event_id ASC)` 唯一确定性单轨执行。
    #[default]
    PriorityThenLexical,
    /// 同优先级下先入库补货（正 delta）后扣减（负 delta）。
    ReplenishFirst,
    /// 同优先级下先扣减（负 delta）后入库补货（正 delta）。
    DeductFirst,
    /// 在有界包络内标记同刻非交换分裂风险（供干跑/验证诊断）。
    SplitEnvelopeBranches,
    /// 写提交模式下遇结果敏感的同刻非交换事件立即拒绝盲写（`409 ambiguous_simultaneous_events`）。
    FailOnAmbiguousSimultaneous,
}

/// 领域无关离散定时动作载荷。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ScheduledActionPayload {
    CancelScheduledEvent {
        target_event_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    AdjustScalarStock {
        entity_iri: String,
        property_iri: String,
        delta: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clamp_zero_with_shortfall_prop: Option<String>,
    },
    SetProperty {
        entity_iri: String,
        property_iri: String,
        value: JsonTerm,
    },
    InvokeActionSchema {
        schema_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor_iri: Option<String>,
        #[serde(default)]
        params: BTreeMap<String, JsonTerm>,
    },
}

/// 持久化于 `LoRef` 的可取消离散调度事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedScheduledEvent {
    pub event_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_sim_time: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_tick: Option<u64>,
    #[serde(default)]
    pub priority: i32,
    pub payload: ScheduledActionPayload,
    #[serde(default)]
    pub cancelled: bool,
}

/// 混合连续/离散通信网格与积分预算配置（`#61`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridHorizonSpec {
    #[serde(default)]
    pub advance_sim_time: f64,
    #[serde(default = "default_max_ticks")]
    pub max_ticks: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comm_dt: Option<f64>,
    #[serde(default = "default_ode_solver_id")]
    pub ode_solver_id: String,
    #[serde(default = "default_dt")]
    pub integration_dt: f64,
    #[serde(default = "default_root_tol")]
    pub root_tol: f64,
    #[serde(default = "default_max_substeps")]
    pub max_substeps: usize,
    #[serde(default = "default_max_hops")]
    pub max_hybrid_hops: usize,
    #[serde(default)]
    pub tie_break: HybridTieBreakPolicy,
}

fn default_max_ticks() -> u64 {
    64
}
fn default_ode_solver_id() -> String {
    "rena.solver.ode_rk45.v1".into()
}
fn default_dt() -> f64 {
    0.05
}
fn default_root_tol() -> f64 {
    1e-9
}
fn default_max_substeps() -> usize {
    10_000
}
fn default_max_hops() -> usize {
    128
}
