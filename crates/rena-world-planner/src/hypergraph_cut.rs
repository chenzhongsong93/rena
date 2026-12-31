//! 因式化 AND-OR 阻塞证明超图、固定字长位集与确定性 Dominator Cut 求解器（`0 HashMap/HashSet`）。

pub use crate::hypergraph_build::build_world_hypergraph;
use rena_world_spi::PrefixMap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// 确定性原子节点唯一键（全程保留完整展开 IRI，杜绝跨命名空间 `local_name` 串扰）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "atom_kind", rename_all = "snake_case")]
pub enum BottleneckAtomKey {
    GoalClause {
        clause_id: String,
        entity_iri: Option<String>,
        predicate_iri: String,
        operator: String,
        target_lexical: String,
    },
    HardShaclShape {
        shape_iri: String,
        focus_node_lexical: Option<String>,
        path_iri: Option<String>,
    },
    ActionPreconditionGuard {
        action_schema_iri: String,
        guard_index: u32,
        canonical_expr: String,
    },
    ResourceBound {
        entity_iri: String,
        stock_predicate_iri: String,
        bound_kind: BoundPolarity,
        bound_value_bp: i128,
        unit_iri: Option<String>,
    },
    SrlRulePremise {
        rule_iri: String,
        stratum: u32,
        predicate_iri: String,
        negated: bool,
        negation_closed: bool,
    },
    MissingFactOrOpenPremise {
        subject_iri: Option<String>,
        predicate_iri: String,
        expected_object_lexical: Option<String>,
    },
    LedgerNogood {
        nogood_id: String,
        assumptions: BTreeSet<String>,
    },
}

impl BottleneckAtomKey {
    /// 确定性协议标识编码（严禁泄漏 Rust `Debug` 格式至外部 Wire JSON）。
    pub fn canonical_id(&self) -> String {
        match self {
            Self::GoalClause {
                clause_id,
                entity_iri,
                predicate_iri,
                operator,
                target_lexical,
            } => format!(
                "{clause_id}:{}|{predicate_iri} {operator} {target_lexical}",
                entity_iri.as_deref().unwrap_or("*")
            ),
            Self::HardShaclShape {
                shape_iri,
                focus_node_lexical,
                path_iri,
            } => format!(
                "shacl:{shape_iri}|{}|{}",
                focus_node_lexical.as_deref().unwrap_or("*"),
                path_iri.as_deref().unwrap_or("*")
            ),
            Self::ActionPreconditionGuard {
                action_schema_iri,
                guard_index,
                ..
            } => format!("{action_schema_iri}#guard:{guard_index}"),
            Self::ResourceBound {
                entity_iri,
                stock_predicate_iri,
                bound_kind,
                bound_value_bp,
                unit_iri,
            } => {
                let op = match bound_kind {
                    BoundPolarity::LowerBound => ">=",
                    BoundPolarity::UpperBound => "<=",
                    BoundPolarity::ExactConservation => "==",
                };
                let val = format_micros_decimal(*bound_value_bp);
                match unit_iri {
                    Some(u) if !u.is_empty() => {
                        format!("bound:{entity_iri}|{stock_predicate_iri} {op} {val} {u}")
                    }
                    _ => format!("bound:{entity_iri}|{stock_predicate_iri} {op} {val}"),
                }
            }
            Self::SrlRulePremise {
                rule_iri,
                stratum,
                predicate_iri,
                negated,
                ..
            } => format!(
                "srl:{rule_iri}@s{stratum}:{}{predicate_iri}",
                if *negated { "NOT " } else { "" }
            ),
            Self::MissingFactOrOpenPremise {
                subject_iri,
                predicate_iri,
                expected_object_lexical,
            } => format!(
                "missing:{}|{predicate_iri}|{}",
                subject_iri.as_deref().unwrap_or("*"),
                expected_object_lexical.as_deref().unwrap_or("*")
            ),
            Self::LedgerNogood { nogood_id, .. } => format!("nogood:{nogood_id}"),
        }
    }
}

/// 将微定点整数 `value_micros` 格式化为固定 6 位小数十进制串（零浮点舍入漂移）。
pub fn format_micros_decimal(value_micros: i128) -> String {
    let sign = if value_micros < 0 { "-" } else { "" };
    let abs = value_micros.unsigned_abs();
    let whole = abs / 1_000_000;
    let frac = abs % 1_000_000;
    format!("{sign}{whole}.{frac:06}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundPolarity {
    LowerBound,
    UpperBound,
    ExactConservation,
}

/// 原子刚性层级：区分绝对不可放松背景公理 B 与可探索候选池 U_relax。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RigidityTier {
    ImmutableBackground,
    RelaxableLatentPremise,
    RelaxableEvidenceMechanism,
    RelaxableTransitionMechanism,
    RelaxableProxyGoal,
}

/// 规划器层预算触发原因（由 `rena-lo-evolve` 1:1 映射至 `rena_lo_verify::BudgetTrigger`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutBudgetTrigger {
    MaxHypergraphNodes,
    MaxDominatorIterations,
    MaxMusOracleCalls,
    MaxAllocBytes,
    MaxElapsedMs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncationAbort {
    pub trigger: CutBudgetTrigger,
    pub consumed: u64,
    pub limit: u64,
    pub remaining_work: u64,
}

/// MUS 与超图割集统一计算配额。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BottleneckCutBudget {
    pub max_hypergraph_nodes: usize,
    pub max_dominator_iterations: usize,
    pub max_mus_oracle_calls: usize,
    pub max_alloc_bytes: usize,
    pub max_elapsed_ms: u64,
}

impl Default for BottleneckCutBudget {
    fn default() -> Self {
        Self {
            max_hypergraph_nodes: 2_048,
            max_dominator_iterations: 64,
            max_mus_oracle_calls: 48,
            max_alloc_bytes: 4 * 1024 * 1024,
            max_elapsed_ms: 200,
        }
    }
}

/// 固定字长确定性位集（零 `HashSet`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedWordBitSet {
    words: Vec<u64>,
    bit_len: usize,
}

impl FixedWordBitSet {
    pub fn new_empty(bit_len: usize) -> Self {
        Self {
            words: vec![0u64; bit_len.div_ceil(64)],
            bit_len,
        }
    }

    pub fn new_full(bit_len: usize) -> Self {
        let mut s = Self {
            words: vec![u64::MAX; bit_len.div_ceil(64)],
            bit_len,
        };
        let rem = bit_len % 64;
        if rem != 0 {
            if let Some(last) = s.words.last_mut() {
                *last = (1u64 << rem) - 1;
            }
        }
        s
    }

    pub fn insert(&mut self, idx: u32) {
        let i = idx as usize;
        if i < self.bit_len {
            self.words[i / 64] |= 1u64 << (i % 64);
        }
    }

    pub fn union_with(&mut self, other: &Self) {
        for (a, &b) in self.words.iter_mut().zip(other.words.iter()) {
            *a |= b;
        }
    }

    pub fn intersect_with(&mut self, other: &Self) {
        for (a, &b) in self.words.iter_mut().zip(other.words.iter()) {
            *a &= b;
        }
    }

    pub fn iter_ones(&self) -> impl Iterator<Item = u32> + '_ {
        self.words.iter().enumerate().flat_map(|(w_idx, &word)| {
            let base = (w_idx * 64) as u32;
            (0..64u32).filter_map(move |b| {
                if (word & (1u64 << b)) != 0 {
                    Some(base + b)
                } else {
                    None
                }
            })
        })
    }
}

#[derive(Debug, Clone)]
pub struct OrNode {
    pub label: String,
    pub initially_satisfied: bool,
    pub leaf_atom: Option<u32>,
    pub incoming_edges: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct AndEdge {
    pub label: String,
    pub prerequisites: Vec<u32>,
    pub own_guards: Vec<u32>,
}

#[derive(Debug, Clone, Default)]
pub struct AndOrHypergraph {
    pub atoms: Vec<(BottleneckAtomKey, RigidityTier)>,
    atom_index: BTreeMap<BottleneckAtomKey, u32>,
    pub or_nodes: Vec<OrNode>,
    pub and_edges: Vec<AndEdge>,
}

impl AndOrHypergraph {
    pub fn intern_atom(&mut self, atom: BottleneckAtomKey, rigidity: RigidityTier) -> u32 {
        if let Some(&idx) = self.atom_index.get(&atom) {
            return idx;
        }
        let idx = self.atoms.len() as u32;
        self.atom_index.insert(atom.clone(), idx);
        self.atoms.push((atom, rigidity));
        idx
    }

    pub fn add_or_node(&mut self, node: OrNode) -> u32 {
        let id = self.or_nodes.len() as u32;
        self.or_nodes.push(node);
        id
    }

    pub fn add_and_edge(&mut self, edge: AndEdge) -> u32 {
        let id = self.and_edges.len() as u32;
        self.and_edges.push(edge);
        id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DominatorCutOutcome {
    Converged {
        dominator_atoms: Vec<BottleneckAtomKey>,
        iterations: usize,
        nodes_evaluated: usize,
        edges_evaluated: usize,
    },
    Truncated(TruncationAbort),
}

/// 确定性 AND-OR 证明超图支配割集求解：前向良基可达性过滤无基底环与空死胡同，计入位集结构体头开销。
pub fn compute_dominator_cut(
    graph: &AndOrHypergraph,
    root_or: u32,
    budget: &BottleneckCutBudget,
) -> DominatorCutOutcome {
    let n_or = graph.or_nodes.len();
    let n_and = graph.and_edges.len();
    let total_nodes = n_or.saturating_add(n_and);
    if total_nodes > budget.max_hypergraph_nodes {
        return DominatorCutOutcome::Truncated(TruncationAbort {
            trigger: CutBudgetTrigger::MaxHypergraphNodes,
            consumed: total_nodes as u64,
            limit: budget.max_hypergraph_nodes as u64,
            remaining_work: (total_nodes - budget.max_hypergraph_nodes) as u64,
        });
    }
    let n_atoms = graph.atoms.len();
    let words = n_atoms.div_ceil(64);
    let per_node = std::mem::size_of::<FixedWordBitSet>()
        .saturating_add(words.saturating_mul(std::mem::size_of::<u64>()));
    let est_bytes = total_nodes.saturating_mul(per_node);
    if est_bytes > budget.max_alloc_bytes {
        return DominatorCutOutcome::Truncated(TruncationAbort {
            trigger: CutBudgetTrigger::MaxAllocBytes,
            consumed: est_bytes as u64,
            limit: budget.max_alloc_bytes as u64,
            remaining_work: total_nodes as u64,
        });
    }
    if root_or as usize >= n_or {
        return DominatorCutOutcome::Converged {
            dominator_atoms: Vec::new(),
            iterations: 0,
            nodes_evaluated: n_or,
            edges_evaluated: n_and,
        };
    }

    // 前向良基可达性标记：隔离纯自环/互锁无基底环及 `!initially_satisfied && incoming.is_empty() && leaf.is_none()` 死胡同。
    let mut wf_or: Vec<bool> = graph
        .or_nodes
        .iter()
        .map(|node| {
            node.initially_satisfied || (node.incoming_edges.is_empty() && node.leaf_atom.is_some())
        })
        .collect();
    let mut wf_and = vec![false; n_and];
    loop {
        let mut wf_changed = false;
        for (e_idx, edge) in graph.and_edges.iter().enumerate() {
            let ok = edge
                .prerequisites
                .iter()
                .all(|&p| wf_or.get(p as usize).copied().unwrap_or(false));
            if ok && !wf_and[e_idx] {
                wf_and[e_idx] = true;
                wf_changed = true;
            }
        }
        for (o_idx, node) in graph.or_nodes.iter().enumerate() {
            if wf_or[o_idx] {
                continue;
            }
            if node
                .incoming_edges
                .iter()
                .any(|&e| wf_and.get(e as usize).copied().unwrap_or(false))
            {
                wf_or[o_idx] = true;
                wf_changed = true;
            }
        }
        if !wf_changed {
            break;
        }
    }

    let start = Instant::now();
    let mut dom_or: Vec<FixedWordBitSet> = graph
        .or_nodes
        .iter()
        .enumerate()
        .map(|(o_idx, node)| {
            if node.initially_satisfied {
                FixedWordBitSet::new_empty(n_atoms)
            } else if !wf_or[o_idx] || node.incoming_edges.is_empty() {
                let mut s = FixedWordBitSet::new_empty(n_atoms);
                if let Some(a) = node.leaf_atom {
                    s.insert(a);
                }
                s
            } else {
                FixedWordBitSet::new_full(n_atoms)
            }
        })
        .collect();
    let mut dom_and: Vec<FixedWordBitSet> = (0..n_and)
        .map(|_| FixedWordBitSet::new_empty(n_atoms))
        .collect();

    let mut converged = false;
    let mut iterations = 0usize;
    for iter in 1..=budget.max_dominator_iterations {
        iterations = iter;
        if start.elapsed().as_millis() as u64 > budget.max_elapsed_ms {
            return DominatorCutOutcome::Truncated(TruncationAbort {
                trigger: CutBudgetTrigger::MaxElapsedMs,
                consumed: start.elapsed().as_millis() as u64,
                limit: budget.max_elapsed_ms,
                remaining_work: (budget.max_dominator_iterations - iter + 1) as u64,
            });
        }
        let mut changed = false;
        for (e_idx, edge) in graph.and_edges.iter().enumerate() {
            if !wf_and[e_idx] {
                continue;
            }
            let mut next = FixedWordBitSet::new_empty(n_atoms);
            for &g in &edge.own_guards {
                next.insert(g);
            }
            for &p in &edge.prerequisites {
                if let Some(ps) = dom_or.get(p as usize) {
                    next.union_with(ps);
                }
            }
            if dom_and[e_idx] != next {
                dom_and[e_idx] = next;
                changed = true;
            }
        }
        for (o_idx, node) in graph.or_nodes.iter().enumerate() {
            if node.initially_satisfied || !wf_or[o_idx] || node.incoming_edges.is_empty() {
                continue;
            }
            let wf_edges: Vec<u32> = node
                .incoming_edges
                .iter()
                .copied()
                .filter(|&e| wf_and.get(e as usize).copied().unwrap_or(false))
                .collect();
            if wf_edges.is_empty() {
                continue;
            }
            let mut next = FixedWordBitSet::new_full(n_atoms);
            for e in wf_edges {
                if let Some(es) = dom_and.get(e as usize) {
                    next.intersect_with(es);
                }
            }
            if dom_or[o_idx] != next {
                dom_or[o_idx] = next;
                changed = true;
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }

    if !converged {
        return DominatorCutOutcome::Truncated(TruncationAbort {
            trigger: CutBudgetTrigger::MaxDominatorIterations,
            consumed: iterations as u64,
            limit: budget.max_dominator_iterations as u64,
            remaining_work: 1,
        });
    }

    let mut cut: Vec<BottleneckAtomKey> = dom_or[root_or as usize]
        .iter_ones()
        .filter_map(|idx| {
            let (atom, rigidity) = graph.atoms.get(idx as usize)?;
            if *rigidity == RigidityTier::ImmutableBackground {
                None
            } else {
                Some(atom.clone())
            }
        })
        .collect();
    cut.sort();
    cut.dedup();
    DominatorCutOutcome::Converged {
        dominator_atoms: cut,
        iterations,
        nodes_evaluated: n_or,
        edges_evaluated: n_and,
    }
}

/// 将尖括号 IRI、前缀名或完整 IRI 安全展开为完整 IRI（剥离 `<...>`，杜绝丢失命名空间）。
pub fn expand_iri_strict(prefixes: &PrefixMap, raw: &str) -> String {
    let mut trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
        trimmed = inner.trim();
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("urn:")
    {
        return trimmed.to_string();
    }
    if let Some((pfx, local)) = trimmed.split_once(':') {
        if let Some(ns) = prefixes.prefixes.get(pfx) {
            return format!("{ns}{local}");
        }
    }
    trimmed.to_string()
}
