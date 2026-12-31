//! 两步离散转移、可取消定时器队列与 C2 四正交布尔轴（`T-FINAL-10` Part A）。

use crate::verdict::VerifyError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 同刻事件并发执行次序策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TieBreakPolicy {
    ReplenishFirst,
    DeductFirst,
    SplitBothBranches,
}

/// 通用离散事件动作种类
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduledEventKind {
    Fulfill { amount: i64 },
    Replenish { amount: i64 },
    Deduct { amount: i64 },
}

/// 可取消离散调度事件
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledEvent {
    pub event_id: String,
    pub tick: u64,
    pub kind: ScheduledEventKind,
    #[serde(default)]
    pub cancelled: bool,
}

/// 单支轨迹最终离散状态
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscreteStepState {
    pub stock: i64,
    pub shortfall_total: i64,
}

/// 转移求值有界包络控制
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepEnvelopeBudget {
    pub max_steps: usize,
    pub max_actions_per_step: usize,
    pub max_branches: usize,
}

impl Default for StepEnvelopeBudget {
    fn default() -> Self {
        Self {
            max_steps: 2,
            max_actions_per_step: 4,
            max_branches: 64,
        }
    }
}

/// C2 四正交布尔轴（严禁折叠为重叠枚举）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct C2ModalFlags {
    pub has_positive_witness: bool,
    pub has_negative_witness: bool,
    pub envelope_coverage_complete: bool,
    pub base_consistent: bool,
}

impl C2ModalFlags {
    /// 仅当基态一致、包络未截断、有正见证且无负反例时才构成全称必然
    pub fn is_must(&self) -> bool {
        self.base_consistent
            && self.envelope_coverage_complete
            && self.has_positive_witness
            && !self.has_negative_witness
    }

    /// 仅当基态一致、包络未截断、无正见证且有负反例时才构成必然排除
    pub fn is_excluded(&self) -> bool {
        self.base_consistent
            && self.envelope_coverage_complete
            && !self.has_positive_witness
            && self.has_negative_witness
    }

    /// 正反分支均存在（视同刻排序或条件而定的偶发分支）
    pub fn is_contingent(&self) -> bool {
        self.has_positive_witness && self.has_negative_witness
    }
}

/// 单支转移求值轨迹摘要
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchTraceSummary {
    pub branch_id: String,
    pub order_decisions: Vec<String>,
    pub final_state: DiscreteStepState,
}

/// 两步离散转移核验请求
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionEvalRequest {
    pub initial_stock: i64,
    pub events: Vec<ScheduledEvent>,
    pub tie_break: TieBreakPolicy,
    pub budget: StepEnvelopeBudget,
}

/// 两步离散转移核验报告
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionEvalReport {
    pub branches: Vec<BranchTraceSummary>,
    pub c2_flags: C2ModalFlags,
    pub min_shortfall: i64,
    pub max_shortfall: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<String>,
}

#[derive(Clone)]
struct SimBranch {
    order_decisions: Vec<String>,
    state: DiscreteStepState,
}

fn apply_event(state: &mut DiscreteStepState, kind: ScheduledEventKind) {
    match kind {
        ScheduledEventKind::Replenish { amount } => {
            state.stock += amount;
        }
        ScheduledEventKind::Fulfill { amount } | ScheduledEventKind::Deduct { amount } => {
            if state.stock >= amount {
                state.stock -= amount;
            } else {
                let deficit = amount - state.stock.max(0);
                state.shortfall_total += deficit;
                state.stock = 0;
            }
        }
    }
}

fn step_with_order(
    mut branch: SimBranch,
    tick_events: &[ScheduledEvent],
    replenish_first: bool,
) -> SimBranch {
    for ev in tick_events {
        if matches!(ev.kind, ScheduledEventKind::Fulfill { .. }) {
            apply_event(&mut branch.state, ev.kind);
        }
    }
    let first_is_replenish = replenish_first;
    let pass_order = if first_is_replenish {
        (true, false)
    } else {
        (false, true)
    };
    for want_replenish in [pass_order.0, pass_order.1] {
        for ev in tick_events {
            let is_rep = matches!(ev.kind, ScheduledEventKind::Replenish { .. });
            let is_ded = matches!(ev.kind, ScheduledEventKind::Deduct { .. });
            if (want_replenish && is_rep) || (!want_replenish && is_ded) {
                apply_event(&mut branch.state, ev.kind);
            }
        }
    }
    if tick_events
        .iter()
        .any(|e| matches!(e.kind, ScheduledEventKind::Replenish { .. }))
        && tick_events
            .iter()
            .any(|e| matches!(e.kind, ScheduledEventKind::Deduct { .. }))
    {
        let label = if replenish_first {
            "replenish_first"
        } else {
            "deduct_first"
        };
        if let Some(t) = tick_events.first().map(|e| e.tick) {
            branch.order_decisions.push(format!("tick_{t}:{label}"));
        }
    }
    branch
}

/// 运行通用离散事件序列有界包络求值
pub fn evaluate_discrete_transitions(
    request: &TransitionEvalRequest,
) -> Result<TransitionEvalReport, VerifyError> {
    if request.budget.max_steps == 0
        || request.budget.max_actions_per_step == 0
        || request.budget.max_branches == 0
    {
        return Err(VerifyError::InvalidInput {
            pointer: "request.budget".to_string(),
            message: "step/action/branch bounds must be positive".to_string(),
        });
    }

    let base_consistent = request.initial_stock >= 0
        && request.events.iter().all(|e| match e.kind {
            ScheduledEventKind::Fulfill { amount }
            | ScheduledEventKind::Replenish { amount }
            | ScheduledEventKind::Deduct { amount } => amount >= 0,
        });

    let mut by_tick: BTreeMap<u64, Vec<ScheduledEvent>> = BTreeMap::new();
    for ev in &request.events {
        if !ev.cancelled {
            by_tick.entry(ev.tick).or_default().push(ev.clone());
        }
    }

    let mut truncation_reason: Option<String> = None;
    let mut envelope_complete = true;

    if by_tick.len() > request.budget.max_steps {
        envelope_complete = false;
        truncation_reason = Some(format!(
            "active tick count {} exceeded max_steps {}",
            by_tick.len(),
            request.budget.max_steps
        ));
    }

    let mut frontier = vec![SimBranch {
        order_decisions: Vec::new(),
        state: DiscreteStepState {
            stock: request.initial_stock,
            shortfall_total: 0,
        },
    }];

    for (tick_idx, (_tick, evs)) in by_tick.iter().enumerate() {
        if tick_idx >= request.budget.max_steps {
            break;
        }
        if evs.len() > request.budget.max_actions_per_step {
            envelope_complete = false;
            truncation_reason = Some(format!(
                "actions per step {} exceeded limit {}",
                evs.len(),
                request.budget.max_actions_per_step
            ));
        }

        let has_both = evs
            .iter()
            .any(|e| matches!(e.kind, ScheduledEventKind::Replenish { .. }))
            && evs
                .iter()
                .any(|e| matches!(e.kind, ScheduledEventKind::Deduct { .. }));

        let mut next_frontier = Vec::new();
        for branch in frontier {
            if next_frontier.len() >= request.budget.max_branches {
                envelope_complete = false;
                truncation_reason.get_or_insert_with(|| {
                    format!(
                        "branch count reached max_branches {}",
                        request.budget.max_branches
                    )
                });
                break;
            }
            match (request.tie_break, has_both) {
                (TieBreakPolicy::SplitBothBranches, true) => {
                    next_frontier.push(step_with_order(branch.clone(), evs, true));
                    if next_frontier.len() < request.budget.max_branches {
                        next_frontier.push(step_with_order(branch, evs, false));
                    } else {
                        envelope_complete = false;
                        truncation_reason.get_or_insert_with(|| {
                            format!(
                                "branch count reached max_branches {}",
                                request.budget.max_branches
                            )
                        });
                    }
                }
                (TieBreakPolicy::DeductFirst, _) => {
                    next_frontier.push(step_with_order(branch, evs, false));
                }
                _ => {
                    next_frontier.push(step_with_order(branch, evs, true));
                }
            }
        }
        frontier = next_frontier;
    }

    let summaries: Vec<BranchTraceSummary> = frontier
        .into_iter()
        .enumerate()
        .map(|(i, b)| BranchTraceSummary {
            branch_id: format!("b_{i}"),
            order_decisions: b.order_decisions,
            final_state: b.state,
        })
        .collect();

    let min_shortfall = summaries
        .iter()
        .map(|b| b.final_state.shortfall_total)
        .min()
        .unwrap_or(0);
    let max_shortfall = summaries
        .iter()
        .map(|b| b.final_state.shortfall_total)
        .max()
        .unwrap_or(0);
    let has_positive_witness = summaries.iter().any(|b| b.final_state.shortfall_total == 0);
    let has_negative_witness = summaries.iter().any(|b| b.final_state.shortfall_total > 0);

    Ok(TransitionEvalReport {
        branches: summaries,
        c2_flags: C2ModalFlags {
            has_positive_witness,
            has_negative_witness,
            envelope_coverage_complete: envelope_complete,
            base_consistent,
        },
        min_shortfall,
        max_shortfall,
        truncation_reason,
    })
}

/// 将 4 组 `due(replenish, cancel, replenish_first)` 基准构造成通用离散转移并求值
pub fn evaluate_due_scenario(
    initial_stock: i64,
    first_step_fulfill: i64,
    replenish_amount: i64,
    cancel_pending: bool,
    tie_break: TieBreakPolicy,
) -> Result<TransitionEvalReport, VerifyError> {
    let mut events = vec![ScheduledEvent {
        event_id: "step1_fulfill".to_string(),
        tick: 1,
        kind: ScheduledEventKind::Fulfill {
            amount: first_step_fulfill,
        },
        cancelled: false,
    }];
    if replenish_amount > 0 {
        events.push(ScheduledEvent {
            event_id: "step2_replenish".to_string(),
            tick: 2,
            kind: ScheduledEventKind::Replenish {
                amount: replenish_amount,
            },
            cancelled: false,
        });
    }
    events.push(ScheduledEvent {
        event_id: "step2_pending_deduct".to_string(),
        tick: 2,
        kind: ScheduledEventKind::Deduct { amount: 2 },
        cancelled: cancel_pending,
    });

    evaluate_discrete_transitions(&TransitionEvalRequest {
        initial_stock,
        events,
        tie_break,
        budget: StepEnvelopeBudget::default(),
    })
}
