//! 请求级因式假设展开与乘积前配额熔断求值器（`T-FINAL-07`）。

use crate::sparse_ledger::{AndOrDerivationEdge, SparseEnsembleLedger};
use crate::verdict::{
    BudgetTrigger, DistinguishingField, DivergingWorldPair, EpistemicVerdictStatus,
    ScopeCoverageCredential, UnlessCondition,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// 请求级有界求值配额（对齐《07》§4.2，按乘积前与尝试次数双硬顶执行）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactoredEvalBudget {
    pub max_active_mechanisms: usize,
    pub max_explicit_assumptions: usize,
    pub max_min_envs_per_prop: usize,
    pub max_env_records_per_req: usize,
    pub max_attempted_merges: usize,
    pub max_proof_nodes: usize,
    pub max_alloc_bytes: usize,
    pub max_elapsed_ms: u64,
}

impl Default for FactoredEvalBudget {
    fn default() -> Self {
        Self {
            max_active_mechanisms: 4,
            max_explicit_assumptions: 32,
            max_min_envs_per_prop: 64,
            max_env_records_per_req: 512,
            max_attempted_merges: 4_096,
            max_proof_nodes: 2_048,
            max_alloc_bytes: 4 * 1024 * 1024,
            max_elapsed_ms: 250,
        }
    }
}

impl FactoredEvalBudget {
    /// 服务端硬上限钳制，防止恶意超大配额触发 DoS
    pub fn clamped(&self) -> Self {
        Self {
            max_active_mechanisms: self.max_active_mechanisms.min(64),
            max_explicit_assumptions: self.max_explicit_assumptions.min(256),
            max_min_envs_per_prop: self.max_min_envs_per_prop.min(1024),
            max_env_records_per_req: self.max_env_records_per_req.min(4096),
            max_attempted_merges: self.max_attempted_merges.min(65_536),
            max_proof_nodes: self.max_proof_nodes.min(16_384),
            max_alloc_bytes: self.max_alloc_bytes.min(16 * 1024 * 1024),
            max_elapsed_ms: self.max_elapsed_ms.min(5_000),
        }
    }
}

/// 求值资源遥测计数
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalTelemetry {
    pub active_mechanism_count: usize,
    pub explicit_assumption_count: usize,
    pub proof_nodes_visited: usize,
    pub attempted_merges: usize,
    pub env_records_allocated: usize,
    pub estimated_alloc_bytes: usize,
    pub elapsed_ms: u64,
    pub subsumed_count: usize,
    pub nogood_rejected_count: usize,
}

/// 单命题因式化求值输出
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactoredPropResult {
    pub target_prop: String,
    pub complete: bool,
    pub verdict: EpistemicVerdictStatus,
    pub minimal_envs: Vec<BTreeSet<String>>,
    pub supporting_mechanisms: Vec<String>,
    pub omitted_mechanisms: Vec<String>,
    pub omitted_assumptions: Vec<String>,
    pub telemetry: EvalTelemetry,
}

/// 竞争机制并存求值结果（严禁按出现顺序钦定冠军）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompetingMechanismsOutcome {
    pub verdict: EpistemicVerdictStatus,
    pub positive_result: FactoredPropResult,
    pub negative_result: FactoredPropResult,
    pub surviving_mechanism_ids: Vec<String>,
    pub omitted_mechanisms: Vec<String>,
}

#[derive(Debug, Clone)]
struct NodeEval {
    envs: Vec<BTreeSet<String>>,
    uses_open_negation: bool,
    any_edge_seen: bool,
    supporting_mechanisms: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy)]
struct TruncationSignal {
    trigger: BudgetTrigger,
    consumed: u64,
    limit: u64,
    remaining_work: u64,
}

impl From<TruncationSignal> for EpistemicVerdictStatus {
    fn from(s: TruncationSignal) -> Self {
        Self::TruncatedBudget {
            trigger: s.trigger,
            consumed: s.consumed,
            limit: s.limit,
            remaining_work: s.remaining_work,
        }
    }
}

struct EvalCtx<'a> {
    ledger: &'a SparseEnsembleLedger,
    budget: &'a FactoredEvalBudget,
    started: Instant,
    telemetry: EvalTelemetry,
    visiting: BTreeSet<String>,
    memo: BTreeMap<String, NodeEval>,
}

impl<'a> EvalCtx<'a> {
    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
    fn check_time(&self) -> Result<(), TruncationSignal> {
        let elapsed = self.elapsed_ms();
        if elapsed >= self.budget.max_elapsed_ms {
            return Err(TruncationSignal {
                trigger: BudgetTrigger::MaxElapsedMs,
                consumed: elapsed,
                limit: self.budget.max_elapsed_ms,
                remaining_work: 1,
            });
        }
        Ok(())
    }

    fn is_nogood(&self, env: &BTreeSet<String>) -> bool {
        self.ledger
            .nogoods()
            .values()
            .any(|ng| ng.assumptions.is_subset(env))
    }

    fn env_bytes(env: &BTreeSet<String>) -> usize {
        64usize.saturating_add(env.iter().map(|s| s.len().saturating_add(24)).sum())
    }

    fn insert_minimal_env(
        &mut self,
        target: &mut Vec<BTreeSet<String>>,
        candidate: BTreeSet<String>,
        remaining_work: u64,
    ) -> Result<(), TruncationSignal> {
        if target.iter().any(|existing| existing.is_subset(&candidate)) {
            self.telemetry.subsumed_count += 1;
            return Ok(());
        }
        target.retain(|existing| !candidate.is_subset(existing));

        if target.len() >= self.budget.max_min_envs_per_prop {
            return Err(TruncationSignal {
                trigger: BudgetTrigger::MaxMinEnvsPerProp,
                consumed: target.len() as u64,
                limit: self.budget.max_min_envs_per_prop as u64,
                remaining_work: remaining_work.max(1),
            });
        }
        if self.telemetry.env_records_allocated >= self.budget.max_env_records_per_req {
            return Err(TruncationSignal {
                trigger: BudgetTrigger::MaxEnvRecordsPerReq,
                consumed: self.telemetry.env_records_allocated as u64,
                limit: self.budget.max_env_records_per_req as u64,
                remaining_work: remaining_work.max(1),
            });
        }
        let added = Self::env_bytes(&candidate);
        if self.telemetry.estimated_alloc_bytes.saturating_add(added) > self.budget.max_alloc_bytes
        {
            return Err(TruncationSignal {
                trigger: BudgetTrigger::MaxAllocBytes,
                consumed: self.telemetry.estimated_alloc_bytes as u64,
                limit: self.budget.max_alloc_bytes as u64,
                remaining_work: remaining_work.max(1),
            });
        }

        self.telemetry.env_records_allocated += 1;
        self.telemetry.estimated_alloc_bytes =
            self.telemetry.estimated_alloc_bytes.saturating_add(added);
        target.push(candidate);
        Ok(())
    }

    fn merge_conjunction(
        &mut self,
        lhs: &[BTreeSet<String>],
        rhs: &[BTreeSet<String>],
    ) -> Result<Vec<BTreeSet<String>>, TruncationSignal> {
        let total_pairs = lhs.len().saturating_mul(rhs.len());
        let mut out = Vec::new();
        let mut idx = 0usize;
        for e1 in lhs {
            for e2 in rhs {
                self.check_time()?;
                let remaining = total_pairs.saturating_sub(idx) as u64;
                if self.telemetry.attempted_merges >= self.budget.max_attempted_merges {
                    return Err(TruncationSignal {
                        trigger: BudgetTrigger::MaxAttemptedMerges,
                        consumed: self.telemetry.attempted_merges as u64,
                        limit: self.budget.max_attempted_merges as u64,
                        remaining_work: remaining.max(1),
                    });
                }
                self.telemetry.attempted_merges += 1;
                idx += 1;

                let mut merged = e1.clone();
                merged.extend(e2.iter().cloned());
                if self.is_nogood(&merged) {
                    self.telemetry.nogood_rejected_count += 1;
                    continue;
                }
                self.insert_minimal_env(&mut out, merged, remaining)?;
            }
        }
        Ok(out)
    }

    fn mechanism_active(&self, edge: &AndOrDerivationEdge) -> bool {
        match &edge.mechanism_id {
            None => true,
            Some(mid) => self
                .ledger
                .mechanisms()
                .get(mid.as_str())
                .is_some_and(|m| m.active),
        }
    }

    fn eval_node(&mut self, prop: &str) -> Result<NodeEval, TruncationSignal> {
        self.check_time()?;
        if let Some(cached) = self.memo.get(prop) {
            return Ok(cached.clone());
        }
        if !self.visiting.insert(prop.to_string()) {
            return Ok(NodeEval {
                envs: Vec::new(),
                uses_open_negation: false,
                any_edge_seen: false,
                supporting_mechanisms: BTreeSet::new(),
            });
        }

        let res = self.eval_node_inner(prop);
        self.visiting.remove(prop);
        if let Ok(ref val) = res {
            self.memo.insert(prop.to_string(), val.clone());
        }
        res
    }

    fn eval_node_inner(&mut self, prop: &str) -> Result<NodeEval, TruncationSignal> {
        if self.telemetry.proof_nodes_visited >= self.budget.max_proof_nodes {
            return Err(TruncationSignal {
                trigger: BudgetTrigger::MaxProofNodes,
                consumed: self.telemetry.proof_nodes_visited as u64,
                limit: self.budget.max_proof_nodes as u64,
                remaining_work: 1,
            });
        }
        self.telemetry.proof_nodes_visited += 1;

        if self.ledger.verified_facts().contains(prop) {
            return Ok(NodeEval {
                envs: vec![BTreeSet::new()],
                uses_open_negation: false,
                any_edge_seen: false,
                supporting_mechanisms: BTreeSet::new(),
            });
        }

        let edges: Vec<AndOrDerivationEdge> = self
            .ledger
            .edges_for(prop)
            .iter()
            .filter(|e| self.mechanism_active(e))
            .cloned()
            .collect();
        if edges.is_empty() {
            return Ok(NodeEval {
                envs: Vec::new(),
                uses_open_negation: false,
                any_edge_seen: false,
                supporting_mechanisms: BTreeSet::new(),
            });
        }

        let mut combined_envs = Vec::new();
        let mut uses_open_negation = false;
        let mut supporting_mechanisms = BTreeSet::new();

        for edge in edges {
            if self.is_nogood(&edge.required_assumptions) {
                self.telemetry.nogood_rejected_count += 1;
                continue;
            }
            let mut edge_refuted = false;
            let mut edge_open_neg = false;
            for neg in &edge.negated_props {
                if self.ledger.verified_facts().contains(neg.as_str()) {
                    edge_refuted = true;
                    break;
                }
                let neg_eval = self.eval_node(neg)?;
                if neg_eval.envs.iter().any(BTreeSet::is_empty) {
                    edge_refuted = true;
                    break;
                }
                if !edge.negation_closed {
                    edge_open_neg = true;
                }
            }
            if edge_refuted {
                continue;
            }

            let mut acc_envs = vec![edge.required_assumptions.clone()];
            let mut edge_open = edge_open_neg;
            let mut edge_mechs = BTreeSet::new();
            if let Some(ref mid) = edge.mechanism_id {
                edge_mechs.insert(mid.clone());
            }

            for req_prop in &edge.required_props {
                let child = self.eval_node(req_prop)?;
                if child.envs.is_empty() {
                    acc_envs.clear();
                    break;
                }
                edge_open |= child.uses_open_negation;
                edge_mechs.extend(child.supporting_mechanisms.iter().cloned());
                if acc_envs.len() == 1 && acc_envs[0].is_empty() {
                    acc_envs = child.envs;
                } else {
                    acc_envs = self.merge_conjunction(&acc_envs, &child.envs)?;
                }
                if acc_envs.is_empty() {
                    break;
                }
            }

            if !acc_envs.is_empty() {
                uses_open_negation |= edge_open;
                supporting_mechanisms.extend(edge_mechs);
                let total = acc_envs.len();
                for (i, env) in acc_envs.into_iter().enumerate() {
                    let rem = total.saturating_sub(i) as u64;
                    self.insert_minimal_env(&mut combined_envs, env, rem)?;
                }
            }
        }

        Ok(NodeEval {
            envs: combined_envs,
            uses_open_negation,
            any_edge_seen: true,
            supporting_mechanisms,
        })
    }
}

fn check_entry_quotas(
    ledger: &SparseEnsembleLedger,
    budget: &FactoredEvalBudget,
    target_prop: &str,
) -> Option<FactoredPropResult> {
    let active_mechs: Vec<String> = ledger
        .mechanisms()
        .values()
        .filter(|m| m.active)
        .map(|m| m.mechanism_id.clone())
        .collect();
    let all_assumps: Vec<String> = ledger.assumptions().keys().cloned().collect();
    let telemetry = EvalTelemetry {
        active_mechanism_count: active_mechs.len(),
        explicit_assumption_count: all_assumps.len(),
        ..Default::default()
    };

    let (trigger, limit, omitted_mechanisms, omitted_assumptions) =
        if active_mechs.len() > budget.max_active_mechanisms {
            (
                BudgetTrigger::MaxActiveMechanisms,
                budget.max_active_mechanisms,
                active_mechs[budget.max_active_mechanisms..].to_vec(),
                Vec::new(),
            )
        } else if all_assumps.len() > budget.max_explicit_assumptions {
            (
                BudgetTrigger::MaxExplicitAssumptions,
                budget.max_explicit_assumptions,
                Vec::new(),
                all_assumps[budget.max_explicit_assumptions..].to_vec(),
            )
        } else {
            return None;
        };
    Some(FactoredPropResult {
        target_prop: target_prop.to_string(),
        complete: false,
        verdict: EpistemicVerdictStatus::TruncatedBudget {
            trigger,
            consumed: limit as u64,
            limit: limit as u64,
            remaining_work: omitted_mechanisms.len().max(omitted_assumptions.len()) as u64,
        },
        minimal_envs: Vec::new(),
        supporting_mechanisms: Vec::new(),
        omitted_mechanisms,
        omitted_assumptions,
        telemetry,
    })
}

/// 在请求内惰性展开因式假设环境，并在乘积展开前及每次合并尝试前严格检查配额
pub fn evaluate_proposition(
    ledger: &SparseEnsembleLedger,
    target_prop: &str,
    budget: &FactoredEvalBudget,
) -> FactoredPropResult {
    let clamped = budget.clamped();
    let budget = &clamped;
    if let Some(early) = check_entry_quotas(ledger, budget, target_prop) {
        return early;
    }

    let telemetry = EvalTelemetry {
        active_mechanism_count: ledger.mechanisms().values().filter(|m| m.active).count(),
        explicit_assumption_count: ledger.assumptions().len(),
        ..Default::default()
    };
    let mut ctx = EvalCtx {
        ledger,
        budget,
        started: Instant::now(),
        telemetry,
        visiting: BTreeSet::new(),
        memo: BTreeMap::new(),
    };

    match ctx.eval_node(target_prop) {
        Err(trunc) => {
            ctx.telemetry.elapsed_ms = ctx.elapsed_ms();
            FactoredPropResult {
                target_prop: target_prop.to_string(),
                complete: false,
                verdict: trunc.into(),
                minimal_envs: Vec::new(),
                supporting_mechanisms: Vec::new(),
                omitted_mechanisms: Vec::new(),
                omitted_assumptions: Vec::new(),
                telemetry: ctx.telemetry,
            }
        }
        Ok(node) => {
            ctx.telemetry.elapsed_ms = ctx.elapsed_ms();
            let verdict = if node.envs.is_empty() {
                if node.any_edge_seen {
                    EpistemicVerdictStatus::RefutedOrInconsistent {
                        reason_code: "NO_CONSISTENT_SUPPORT".into(),
                        details: vec![format!(
                            "all derivations for '{target_prop}' failed or hit nogoods"
                        )],
                    }
                } else {
                    EpistemicVerdictStatus::UnknownUnobserved {
                        missing_premises: vec![target_prop.to_string()],
                    }
                }
            } else if node.envs.len() == 1 && node.envs[0].is_empty() && !node.uses_open_negation {
                EpistemicVerdictStatus::CertifiedInK
            } else {
                let mut atoms = BTreeSet::new();
                for e in &node.envs {
                    atoms.extend(e.iter().cloned());
                }
                let mut unless_conditions: Vec<UnlessCondition> = atoms
                    .into_iter()
                    .map(|a| UnlessCondition {
                        condition_id: format!("verify_assumption:{a}"),
                        description: format!("assumption '{a}' holds without hidden refutation"),
                        distinguishing_field: Some(a),
                    })
                    .collect();
                if node.uses_open_negation {
                    unless_conditions.push(UnlessCondition {
                        condition_id: "open_world_negation".into(),
                        description: "negated subgoals not closed by completeness credential"
                            .into(),
                        distinguishing_field: None,
                    });
                }
                EpistemicVerdictStatus::ConditionallySupported {
                    unless_conditions,
                    if_observed: Vec::new(),
                    covered_scope: ScopeCoverageCredential {
                        closure_complete: !node.uses_open_negation,
                        valid_from_cursor: ledger.snapshot_ref().cursor,
                        ..Default::default()
                    },
                }
            };
            FactoredPropResult {
                target_prop: target_prop.to_string(),
                complete: true,
                verdict,
                minimal_envs: node.envs,
                supporting_mechanisms: node.supporting_mechanisms.into_iter().collect(),
                omitted_mechanisms: Vec::new(),
                omitted_assumptions: Vec::new(),
                telemetry: ctx.telemetry,
            }
        }
    }
}

/// 竞争机制并存求值：严禁按出现顺序钦定冠军，同时保留所有未证伪机制
pub fn evaluate_competing_mechanisms(
    ledger: &SparseEnsembleLedger,
    positive_prop: &str,
    negative_prop: &str,
    budget: &FactoredEvalBudget,
) -> CompetingMechanismsOutcome {
    let pos_res = evaluate_proposition(ledger, positive_prop, budget);
    let neg_res = evaluate_proposition(ledger, negative_prop, budget);
    let mut surviving_set = BTreeSet::new();
    if pos_res.complete && !pos_res.minimal_envs.is_empty() {
        surviving_set.extend(pos_res.supporting_mechanisms.iter().cloned());
    }
    if neg_res.complete && !neg_res.minimal_envs.is_empty() {
        surviving_set.extend(neg_res.supporting_mechanisms.iter().cloned());
    }
    let surviving_mechanism_ids: Vec<String> = surviving_set.into_iter().collect();
    let omitted_mechanisms = if !pos_res.omitted_mechanisms.is_empty() {
        pos_res.omitted_mechanisms.clone()
    } else {
        neg_res.omitted_mechanisms.clone()
    };

    let verdict = if !pos_res.complete {
        pos_res.verdict.clone()
    } else if !neg_res.complete {
        neg_res.verdict.clone()
    } else if !pos_res.minimal_envs.is_empty() && !neg_res.minimal_envs.is_empty() {
        EpistemicVerdictStatus::UnidentifiedCompetingWorlds {
            diverging_pair: DivergingWorldPair {
                positive_world_id: positive_prop.to_string(),
                negative_world_id: negative_prop.to_string(),
                shared_authorized_observation: BTreeMap::new(),
            },
            distinguishing_fields: vec![DistinguishingField {
                field_name: "discriminating_mechanism_experiment".into(),
                acquisition_cost: 1,
                positive_value: Some(serde_json::json!(positive_prop)),
                negative_value: Some(serde_json::json!(negative_prop)),
            }],
        }
    } else if !pos_res.minimal_envs.is_empty() {
        pos_res.verdict.clone()
    } else if !neg_res.minimal_envs.is_empty() {
        neg_res.verdict.clone()
    } else {
        EpistemicVerdictStatus::UnknownUnobserved {
            missing_premises: vec![positive_prop.to_string(), negative_prop.to_string()],
        }
    };

    CompetingMechanismsOutcome {
        verdict,
        positive_result: pos_res,
        negative_result: neg_res,
        surviving_mechanism_ids,
        omitted_mechanisms,
    }
}
