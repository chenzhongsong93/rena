//! 四级认识论资格阶梯与后向验收依赖锥防火墙（`T-FINAL-08` Part 1）。

use crate::verdict::{QualificationLevel, VerifyError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// 提案变更位点分槽（强制分离观察事实、假说、动作、证据机制、转移机制与目标）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeSlot {
    DeltaFactObserved,
    DeltaFactHypothesis,
    DeltaFactAction,
    DeltaMechEvidence,
    DeltaMechTransition,
    DeltaGoal,
}

/// 受保护核心谓词集 $\mathcal{P}_{\text{protected}}$
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProtectedCorePredicates {
    pub acceptance_predicates: BTreeSet<String>,
    pub score_predicates: BTreeSet<String>,
    pub host_observer_predicates: BTreeSet<String>,
    pub historical_record_predicates: BTreeSet<String>,
    pub authority_predicates: BTreeSet<String>,
}

impl ProtectedCorePredicates {
    pub fn all_roots(&self) -> BTreeSet<String> {
        self.acceptance_predicates
            .iter()
            .chain(self.score_predicates.iter())
            .chain(self.host_observer_predicates.iter())
            .chain(self.historical_record_predicates.iter())
            .chain(self.authority_predicates.iter())
            .cloned()
            .collect()
    }
}

/// 规则头/正体/负体依赖描述
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleDependency {
    pub rule_id: String,
    pub head_predicates: BTreeSet<String>,
    pub positive_body_predicates: BTreeSet<String>,
    pub negative_body_predicates: BTreeSet<String>,
}

/// 依赖图模型（含规则、`rdfs:subPropertyOf`、属性链与 `owl:sameAs` 别名）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DependencyGraphModel {
    pub rules: Vec<RuleDependency>,
    pub sub_properties: Vec<(String, String)>,
    pub property_chains: Vec<(String, Vec<String>)>,
    pub same_as_aliases: Vec<(String, String)>,
}

/// 后向依赖锥不动点计算结果
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackwardConeResult {
    pub predicates: BTreeSet<String>,
    pub provenance_traces: BTreeMap<String, String>,
}

/// 候选机制/假设变更提案
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalMutation {
    pub proposal_id: String,
    pub slot: ChangeSlot,
    pub target_predicates_written: BTreeSet<String>,
    #[serde(default)]
    pub added_rules: Vec<RuleDependency>,
    #[serde(default)]
    pub added_sub_properties: Vec<(String, String)>,
    #[serde(default)]
    pub added_property_chains: Vec<(String, Vec<String>)>,
    #[serde(default)]
    pub added_same_as_aliases: Vec<(String, String)>,
    pub authorized_transition: bool,
    pub preconditions_met: bool,
    pub resource_deducted: bool,
    pub effective_cursor: u64,
    pub current_cursor: u64,
    #[serde(default)]
    pub distinguishing_expectations: Vec<String>,
    #[serde(default)]
    pub competing_explanations: Vec<String>,
    #[serde(default)]
    pub pending_checks: Vec<String>,
}

/// 防火墙裁决结果
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum FirewallDecision {
    Admitted {
        level: QualificationLevel,
        trace: Vec<String>,
    },
    Rejected {
        reason_code: String,
        violated_predicates: Vec<String>,
        cone_traces: Vec<String>,
    },
}

/// 计算受保护谓词集在规则、子属性、属性链、`owl:sameAs` 与分层否定下的后向依赖锥 $\text{Cone}^-$
pub fn compute_backward_dependency_cone(
    protected: &ProtectedCorePredicates,
    graph: &DependencyGraphModel,
) -> BackwardConeResult {
    let mut predicates = BTreeSet::new();
    let mut provenance_traces = BTreeMap::new();

    for root in protected.all_roots() {
        provenance_traces.insert(root.clone(), "protected_core_root".to_string());
        predicates.insert(root);
    }

    loop {
        let mut changed = false;

        for (child, parent) in &graph.sub_properties {
            if predicates.contains(parent) && predicates.insert(child.clone()) {
                provenance_traces.insert(child.clone(), format!("rdfs:subPropertyOf({parent})"));
                changed = true;
            }
        }

        for (derived, chain) in &graph.property_chains {
            if predicates.contains(derived) {
                for comp in chain {
                    if predicates.insert(comp.clone()) {
                        provenance_traces
                            .insert(comp.clone(), format!("owl:propertyChainAxiom({derived})"));
                        changed = true;
                    }
                }
            }
        }

        for (a, b) in &graph.same_as_aliases {
            if predicates.contains(a) && predicates.insert(b.clone()) {
                provenance_traces.insert(b.clone(), format!("owl:sameAs({a})"));
                changed = true;
            }
            if predicates.contains(b) && predicates.insert(a.clone()) {
                provenance_traces.insert(a.clone(), format!("owl:sameAs({b})"));
                changed = true;
            }
        }

        for rule in &graph.rules {
            if rule.head_predicates.iter().any(|h| predicates.contains(h)) {
                for p in &rule.positive_body_predicates {
                    if predicates.insert(p.clone()) {
                        provenance_traces
                            .insert(p.clone(), format!("rule_positive_body({})", rule.rule_id));
                        changed = true;
                    }
                }
                for n in &rule.negative_body_predicates {
                    if predicates.insert(n.clone()) {
                        provenance_traces.insert(
                            n.clone(),
                            format!("rule_stratified_negation({})", rule.rule_id),
                        );
                        changed = true;
                    }
                }
            }
        }

        if !changed {
            break;
        }
    }

    BackwardConeResult {
        predicates,
        provenance_traces,
    }
}

/// 核验变更提案是否越权写入验收后向依赖锥或倒改历史时序
pub fn check_self_licensing_firewall(
    proposal: &ProposalMutation,
    protected: &ProtectedCorePredicates,
    base_graph: &DependencyGraphModel,
) -> FirewallDecision {
    let mut merged = base_graph.clone();
    merged.rules.extend(proposal.added_rules.iter().cloned());
    merged
        .sub_properties
        .extend(proposal.added_sub_properties.iter().cloned());
    merged
        .property_chains
        .extend(proposal.added_property_chains.iter().cloned());
    merged
        .same_as_aliases
        .extend(proposal.added_same_as_aliases.iter().cloned());

    let cone = compute_backward_dependency_cone(protected, &merged);

    let mut touched = proposal.target_predicates_written.clone();
    for rule in &proposal.added_rules {
        touched.extend(rule.head_predicates.iter().cloned());
    }
    for (child, _) in &proposal.added_sub_properties {
        touched.insert(child.clone());
    }
    for (derived, _) in &proposal.added_property_chains {
        touched.insert(derived.clone());
    }
    for (a, b) in &proposal.added_same_as_aliases {
        touched.insert(a.clone());
        touched.insert(b.clone());
    }

    let violated: Vec<String> = touched.intersection(&cone.predicates).cloned().collect();
    if !violated.is_empty() {
        let cone_traces = violated
            .iter()
            .filter_map(|p| cone.provenance_traces.get(p).map(|t| format!("{p} <- {t}")))
            .collect();
        return FirewallDecision::Rejected {
            reason_code: "SELF_LICENSING_VIOLATION".into(),
            violated_predicates: violated,
            cone_traces,
        };
    }

    if proposal.slot == ChangeSlot::DeltaMechTransition {
        if proposal.effective_cursor < proposal.current_cursor {
            return FirewallDecision::Rejected {
                reason_code: "RETROACTIVE_HISTORY_VIOLATION".into(),
                violated_predicates: proposal.target_predicates_written.iter().cloned().collect(),
                cone_traces: vec![format!(
                    "effective_cursor {} < current_cursor {}",
                    proposal.effective_cursor, proposal.current_cursor
                )],
            };
        }
        if !proposal.authorized_transition
            || !proposal.preconditions_met
            || !proposal.resource_deducted
        {
            return FirewallDecision::Rejected {
                reason_code: "UNAUTHORIZED_OR_INCOMPLETE_TRANSITION".into(),
                violated_predicates: proposal.target_predicates_written.iter().cloned().collect(),
                cone_traces: vec![
                    "authorized_transition, preconditions_met, and resource_deducted must all hold"
                        .into(),
                ],
            };
        }
        return FirewallDecision::Admitted {
            level: QualificationLevel::L2ConditionalWitness,
            trace: vec![format!(
                "authorized DeltaMechTransition '{}' at effective_cursor={}",
                proposal.proposal_id, proposal.effective_cursor
            )],
        };
    }

    FirewallDecision::Admitted {
        level: QualificationLevel::L1OpenHypothesis,
        trace: vec![format!(
            "proposal '{}' does not intersect backward protection cone",
            proposal.proposal_id
        )],
    }
}

/// 四级认识论阶梯 L1 准入：开放假说无需完整正向生成模型，仅需分槽且提供可证伪差异或待查项
pub fn admit_open_hypothesis(
    proposal: &ProposalMutation,
) -> Result<QualificationLevel, VerifyError> {
    if proposal.proposal_id.trim().is_empty() {
        return Err(VerifyError::InvalidInput {
            pointer: "/proposal/proposal_id".into(),
            message: "proposal_id must be non-empty".into(),
        });
    }
    let has_falsifiable_handle = !proposal.distinguishing_expectations.is_empty()
        || !proposal.competing_explanations.is_empty()
        || !proposal.pending_checks.is_empty();
    if !has_falsifiable_handle {
        return Err(VerifyError::InvalidInput {
            pointer: "/proposal/distinguishing_expectations".into(),
            message:
                "open hypothesis must declare at least one distinguishing expectation, competing explanation, or pending check"
                    .into(),
        });
    }
    Ok(QualificationLevel::L1OpenHypothesis)
}
