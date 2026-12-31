//! SRL 1.2 跨写 Proof-DAG DRed 与非单调分层混合写增量维护会话（Issue #152 `T-05`, `T-06`）

use rena_rdf::datetime::DateTime;
use rena_rdf::term::{Literal, NamedNode, Term};
use std::collections::{HashMap, HashSet, VecDeque};

use super::ast::{SrlRule, SrlRuleSet};
use super::depgraph::Stratum;
use super::eval::{instantiate_data, EvalCx, SrlFnEvaluator, SrlGraph, SrlRunStats, SrlTriple};
use super::id_eval::{
    compile_head_patterns, compile_rule_plan, eval_rule_from_seed, merge_id_outputs_with_dag,
    unify_id_triple, CompiledRulePlan, IdPatTriple, IdSegment, IdSlotRow,
};
use super::id_graph::{IdTriple, SrlId, SrlIdGraph, SrlTermInterner};
use super::proof::{
    CompactDerivation, SrlDerivationRecord, SrlProofLimits, SrlProofNode, SrlProofStore,
};
use super::static_meta::{analyze_ruleset_static, IncrementalCapability, SrlStaticMeta};
use crate::engine::MaterializeLimits;
use crate::error::ReasonerError;

const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";

/// 本轮 `apply_delta` 实际采用的执行策略
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SrlIncrementalMode {
    FullDred,
    StratifiedFallback,
    #[default]
    FullRecompute,
}

/// 跨写增删增量维护结果摘要
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SrlDeltaOutcome {
    pub retracted: usize,
    pub added: usize,
    pub used_mode: SrlIncrementalMode,
    pub stats: SrlRunStats,
}

/// 有状态 SRL 增量维护会话（整数 `SrlIdGraph` + Proof-DAG `dependents`）
pub struct SrlIncrementalSession {
    ruleset: SrlRuleSet,
    strata: Vec<Stratum>,
    meta: SrlStaticMeta,
    interner: SrlTermInterner,
    graph: SrlIdGraph,
    plans: Vec<CompiledRulePlan>,
    head_pats: Vec<Vec<IdPatTriple>>,
    data_facts: HashSet<u32>,
    proof_store: SrlProofStore,
    /// Proof-DAG 正向/反向支持索引：不受 `proof_limits.max_proof_steps` 截断影响
    dependents: HashMap<u32, HashSet<u32>>,
    dag_premises: HashMap<u32, Vec<u32>>,
    fact_stratum: HashMap<u32, u16>,
    dag_incomplete: bool,
    initialized: bool,
    limits: MaterializeLimits,
    proof_limits: SrlProofLimits,
}

impl SrlIncrementalSession {
    pub fn new(
        ruleset: &SrlRuleSet,
        strata: &[Stratum],
        limits: MaterializeLimits,
        proof_limits: SrlProofLimits,
    ) -> Result<Self, ReasonerError> {
        if !ruleset.imports.is_empty() {
            return Err(ReasonerError::Unsupported(format!(
                "IMPORTS 未经解析（{} 项）",
                ruleset.imports.len()
            )));
        }
        let meta = analyze_ruleset_static(ruleset);
        let rules: Vec<&SrlRule> = ruleset.rules().collect();
        let mut interner = SrlTermInterner::default();
        let mut proof_store = SrlProofStore {
            rule_ids: rules.iter().map(|r| r.id.clone()).collect(),
            ..Default::default()
        };
        let mut plans = Vec::with_capacity(rules.len());
        let mut head_pats = Vec::with_capacity(rules.len());
        for (ri, r) in rules.iter().enumerate() {
            let mut plan = compile_rule_plan(ri, r, &mut interner, None, &mut proof_store)?;
            let hp = if meta.has_head_bnode {
                Vec::new()
            } else {
                compile_head_patterns(r, &mut plan.vars, &mut interner, None, &mut proof_store)?
            };
            plans.push(plan);
            head_pats.push(hp);
        }

        Ok(Self {
            ruleset: ruleset.clone(),
            strata: strata.to_vec(),
            meta,
            interner,
            graph: SrlIdGraph::new(true),
            plans,
            head_pats,
            data_facts: HashSet::new(),
            proof_store,
            dependents: HashMap::new(),
            dag_premises: HashMap::new(),
            fact_stratum: HashMap::new(),
            dag_incomplete: false,
            initialized: false,
            limits,
            proof_limits,
        })
    }

    pub fn capability(&self) -> IncrementalCapability {
        if self.dag_incomplete {
            IncrementalCapability::FullRecompute
        } else {
            self.meta.incremental_capability
        }
    }

    /// 显式标记 Proof-DAG 边表不完备（Fail-Closed 退化验证钩子）
    pub fn debug_mark_dag_incomplete(&mut self) {
        self.dag_incomplete = true;
    }

    pub fn init(
        &mut self,
        base: impl IntoIterator<Item = SrlTriple>,
        fne: &dyn SrlFnEvaluator,
    ) -> Result<SrlDeltaOutcome, ReasonerError> {
        self.clear_runtime_state();
        for (s, p, o) in base {
            let it = self.intern_triple_owned(&s, &p, &o)?;
            self.graph.insert_fact(it, true);
        }
        let stats = self.run_strata_from(0, false, fne)?;
        self.initialized = true;
        Ok(SrlDeltaOutcome {
            retracted: 0,
            added: self.graph.live_derived_len(),
            used_mode: match self.capability() {
                IncrementalCapability::FullDred => SrlIncrementalMode::FullDred,
                IncrementalCapability::StratifiedFallback => SrlIncrementalMode::StratifiedFallback,
                IncrementalCapability::FullRecompute => SrlIncrementalMode::FullRecompute,
            },
            stats,
        })
    }

    pub fn derived_graph(&mut self) -> Result<SrlGraph, ReasonerError> {
        self.graph.materialize_derived(&mut self.interner, None)
    }

    pub fn ground_contains(&mut self, t: &SrlTriple) -> Result<bool, ReasonerError> {
        let Some(it) = self.try_lookup_triple(t)? else {
            return Ok(false);
        };
        Ok(self.graph.contains_id(&it, true))
    }

    pub fn derived_contains(&mut self, t: &SrlTriple) -> Result<bool, ReasonerError> {
        let Some(it) = self.try_lookup_triple(t)? else {
            return Ok(false);
        };
        let Some(idx) = self.graph.fact_idx_if_alive(&it) else {
            return Ok(false);
        };
        Ok(self.graph.is_derived_idx(idx))
    }

    pub fn derivations(
        &mut self,
    ) -> Result<HashMap<SrlTriple, SrlDerivationRecord>, ReasonerError> {
        self.proof_store
            .materialize_all(&self.graph, &mut self.interner, None)
    }

    pub fn build_proof(
        &mut self,
        target: &SrlTriple,
        max_depth: usize,
    ) -> Result<SrlProofNode, ReasonerError> {
        let it = self.intern_triple_owned(&target.0, &target.1, &target.2)?;
        let Some(idx) = self.graph.fact_idx_if_alive(&it) else {
            return Ok(SrlProofNode::RecordMissing {
                triple: target.clone(),
            });
        };
        self.proof_store.build_proof_node_for_fact(
            idx,
            &self.graph,
            &mut self.interner,
            None,
            max_depth,
        )
    }

    pub fn apply_delta(
        &mut self,
        del: &[SrlTriple],
        ins: &[SrlTriple],
        fne: &dyn SrlFnEvaluator,
    ) -> Result<SrlDeltaOutcome, ReasonerError> {
        let mut ins_set: Vec<IdTriple> = Vec::with_capacity(ins.len());
        let mut ins_dedup: HashSet<IdTriple> = HashSet::with_capacity(ins.len());
        for t in ins {
            let it = self.intern_triple_owned(&t.0, &t.1, &t.2)?;
            if ins_dedup.insert(it) {
                ins_set.push(it);
            }
        }

        let mut del_g0: Vec<u32> = Vec::new();
        let mut del_dedup: HashSet<u32> = HashSet::new();
        for t in del {
            let Some(it) = self.try_lookup_triple(t)? else {
                continue;
            };
            if ins_dedup.contains(&it) {
                continue; // 同一事务删后复插：保持断言存在
            }
            if let Some(idx) = self.graph.fact_idx_if_alive(&it) {
                if self.graph.is_ground_idx(idx) && del_dedup.insert(idx) {
                    del_g0.push(idx);
                }
            }
        }

        let mut ins_promoted: Vec<u32> = Vec::new();
        let mut ins_new: Vec<IdTriple> = Vec::new();
        for it in ins_set {
            match self.graph.fact_idx_if_alive(&it) {
                Some(idx) if self.graph.is_ground_idx(idx) => {}
                Some(idx) => ins_promoted.push(idx),
                None => ins_new.push(it),
            }
        }

        if del_g0.is_empty() && ins_promoted.is_empty() && ins_new.is_empty() {
            return Ok(SrlDeltaOutcome {
                retracted: 0,
                added: 0,
                used_mode: match self.capability() {
                    IncrementalCapability::FullDred => SrlIncrementalMode::FullDred,
                    IncrementalCapability::StratifiedFallback => {
                        SrlIncrementalMode::StratifiedFallback
                    }
                    IncrementalCapability::FullRecompute => SrlIncrementalMode::FullRecompute,
                },
                stats: SrlRunStats::default(),
            });
        }

        if !self.initialized
            || self.dag_incomplete
            || self.meta.incremental_capability == IncrementalCapability::FullRecompute
        {
            return self.apply_full_recompute(&del_g0, &ins_promoted, &ins_new, fne);
        }

        match self.meta.incremental_capability {
            IncrementalCapability::FullDred => {
                self.apply_full_dred(&del_g0, &ins_promoted, &ins_new, fne)
            }
            IncrementalCapability::StratifiedFallback => {
                self.apply_stratified_fallback(&del_g0, &ins_promoted, &ins_new, fne)
            }
            IncrementalCapability::FullRecompute => {
                self.apply_full_recompute(&del_g0, &ins_promoted, &ins_new, fne)
            }
        }
    }

    fn apply_full_recompute(
        &mut self,
        del_g0: &[u32],
        ins_promoted: &[u32],
        ins_new: &[IdTriple],
        fne: &dyn SrlFnEvaluator,
    ) -> Result<SrlDeltaOutcome, ReasonerError> {
        let mut base_triples = Vec::with_capacity(self.graph.live_ground_len() + ins_new.len());
        let del_set: HashSet<u32> = del_g0.iter().copied().collect();
        let promo_set: HashSet<u32> = ins_promoted.iter().copied().collect();
        for i in 0..self.graph.total_slots() as u32 {
            if (self.graph.is_ground_idx(i) && !del_set.contains(&i)) || promo_set.contains(&i) {
                base_triples.push(self.graph.triple(i));
            }
        }
        base_triples.extend_from_slice(ins_new);

        let before_derived: HashSet<IdTriple> = self
            .graph
            .iter_derived_indices()
            .map(|i| self.graph.triple(i))
            .collect();

        self.clear_runtime_state();
        for it in base_triples {
            self.graph.insert_fact(it, true);
        }
        let stats = self.run_strata_from(0, false, fne)?;
        self.initialized = true;

        let after_derived: HashSet<IdTriple> = self
            .graph
            .iter_derived_indices()
            .map(|i| self.graph.triple(i))
            .collect();
        let retracted = before_derived.difference(&after_derived).count();
        let added = after_derived.difference(&before_derived).count();
        Ok(SrlDeltaOutcome {
            retracted,
            added,
            used_mode: SrlIncrementalMode::FullRecompute,
            stats,
        })
    }

    fn apply_full_dred(
        &mut self,
        del_g0: &[u32],
        ins_promoted: &[u32],
        ins_new: &[IdTriple],
        fne: &dyn SrlFnEvaluator,
    ) -> Result<SrlDeltaOutcome, ReasonerError> {
        let del_g0_set: HashSet<u32> = del_g0.iter().copied().collect();
        let promo_set: HashSet<u32> = ins_promoted.iter().copied().collect();

        // 1. Over-Deletion 闭集 BFS
        let mut od_all: HashSet<u32> = HashSet::new();
        let mut queue = VecDeque::new();
        for &d in del_g0 {
            if od_all.insert(d) {
                queue.push_back(d);
            }
        }
        while let Some(u) = queue.pop_front() {
            if let Some(deps) = self.dependents.get(&u) {
                for &dep in deps {
                    if !self.graph.is_alive_idx(dep) {
                        continue;
                    }
                    if self.graph.is_ground_idx(dep) && !del_g0_set.contains(&dep) {
                        continue;
                    }
                    if promo_set.contains(&dep) {
                        continue;
                    }
                    if od_all.insert(dep) {
                        queue.push_back(dep);
                    }
                }
            }
        }

        // >60% 整库保护性全量重算
        if od_all.len() * 10 > self.graph.live_total_len().max(1) * 6 && od_all.len() > 64 {
            return self.apply_full_recompute(del_g0, ins_promoted, ins_new, fne);
        }

        let before_derived_total = self.graph.live_derived_len();
        let before_derived_in_od: HashSet<u32> = od_all
            .iter()
            .copied()
            .filter(|&u| self.graph.is_derived_idx(u))
            .collect();
        let before_derived_promo_outside_od = ins_promoted
            .iter()
            .filter(|&&p| !od_all.contains(&p) && self.graph.is_derived_idx(p))
            .count();
        let untouched_derived = before_derived_total
            .saturating_sub(before_derived_in_od.len() + before_derived_promo_outside_od);

        // 2. 撤回 OD 集 + 应用极性迁移 + DATA 恢复
        for &u in &od_all {
            self.retire_derived_or_ground(u);
        }

        let mut frontier: Vec<(u32, SrlId)> =
            Vec::with_capacity(ins_promoted.len() + ins_new.len() + self.data_facts.len());
        for &pidx in ins_promoted {
            let t = self.graph.triple(pidx);
            self.unlink_dag_fact(pidx);
            self.proof_store.remove_fact(pidx);
            self.fact_stratum.remove(&pidx);
            self.graph.promote_to_ground(pidx);
            frontier.push((pidx, t.p));
        }
        for &it in ins_new {
            let (idx, _) = self.graph.insert_fact(it, true);
            frontier.push((idx, it.p));
        }

        let data_to_restore: Vec<u32> = self
            .data_facts
            .iter()
            .copied()
            .filter(|&df| !self.graph.is_alive_idx(df))
            .collect();
        for df in data_to_restore {
            let t = self.graph.triple(df);
            self.graph.insert_fact(t, false);
            self.fact_stratum.insert(df, 0);
            if self.proof_store.len() < self.proof_limits.max_proof_steps {
                self.proof_store.insert(CompactDerivation {
                    conclusion_fact_idx: df,
                    rule_index: None,
                    stratum: 0,
                    round: 0,
                    is_data_block: true,
                    bindings: Vec::new(),
                    positive_premises: Vec::new(),
                    negative_guards: Vec::new(),
                    filter_guards: Vec::new(),
                });
            }
            frontier.push((df, t.p));
        }

        // 3. 目标头合一局部重推导 `R_new`（对所有待验证失活 OD 事实）
        let mut cx = make_eval_cx(fne);
        let mut dummy_truncated = false;
        let num_strata = self.strata.len();
        for &cand_idx in &od_all {
            if self.graph.is_alive_idx(cand_idx) {
                continue;
            }
            let cand = self.graph.triple(cand_idx);
            'rule_search: for stratum_idx in 0..num_strata {
                let st_rules: Vec<usize> = self.strata[stratum_idx]
                    .once
                    .iter()
                    .chain(self.strata[stratum_idx].general.iter())
                    .copied()
                    .collect();
                for ri in st_rules {
                    let plan = &self.plans[ri];
                    for hpat in &self.head_pats[ri] {
                        let Some(seed) = unify_id_triple(
                            hpat,
                            cand,
                            plan.vars.num_vars(),
                            &mut self.interner,
                            None,
                        )?
                        else {
                            continue;
                        };
                        let items = eval_rule_from_seed(
                            plan,
                            seed,
                            &mut self.graph,
                            &mut self.interner,
                            None,
                            &self.proof_store,
                            &mut cx,
                            true,
                            None,
                        )?;
                        let mut local_edges: Vec<(u32, Vec<u32>)> = Vec::new();
                        let added_idxs = merge_id_outputs_with_dag(
                            items,
                            ri,
                            stratum_idx,
                            1,
                            &mut self.graph,
                            &mut frontier,
                            &self.limits,
                            &mut self.proof_store,
                            &self.proof_limits,
                            &mut dummy_truncated,
                            true,
                            &plan.vars,
                            &mut |fidx, prems| local_edges.push((fidx, prems.to_vec())),
                        )?;
                        for (fidx, prems) in local_edges {
                            record_dag_edge(
                                &mut self.dependents,
                                &mut self.dag_premises,
                                &mut self.fact_stratum,
                                fidx,
                                stratum_idx as u16,
                                prems,
                            );
                        }
                        if !added_idxs.is_empty() && self.graph.is_alive_idx(cand_idx) {
                            break 'rule_search;
                        }
                    }
                }
            }
        }

        // 4. 基于 frontier 进行层间/层内 Gauss-Seidel Semi-Naive 前向再闭环
        let stats = self.propagate_frontier_semi_naive(frontier, &mut cx)?;

        let survived_or_reborn_derived = before_derived_in_od
            .iter()
            .filter(|&&u| self.graph.is_derived_idx(u))
            .count();
        let retracted = before_derived_in_od
            .len()
            .saturating_sub(survived_or_reborn_derived)
            + before_derived_promo_outside_od;
        let net_new = self
            .graph
            .live_derived_len()
            .saturating_sub(untouched_derived + survived_or_reborn_derived);

        Ok(SrlDeltaOutcome {
            retracted,
            added: net_new,
            used_mode: SrlIncrementalMode::FullDred,
            stats,
        })
    }

    fn apply_stratified_fallback(
        &mut self,
        del_g0: &[u32],
        ins_promoted: &[u32],
        ins_new: &[IdTriple],
        fne: &dyn SrlFnEvaluator,
    ) -> Result<SrlDeltaOutcome, ReasonerError> {
        let mut changed_preds: HashSet<SrlId> = HashSet::new();
        for &idx in del_g0 {
            changed_preds.insert(self.graph.triple(idx).p);
        }
        for &idx in ins_promoted {
            changed_preds.insert(self.graph.triple(idx).p);
        }
        for &it in ins_new {
            changed_preds.insert(it.p);
        }

        // 双重最小受影响层 s_min（体读依赖 + 头模板被删 G0 去遮蔽）
        let mut s_min: Option<usize> = None;
        for (s_idx, st) in self.strata.iter().enumerate() {
            let mut touched = false;
            for &ri in st.once.iter().chain(st.general.iter()) {
                let (preds, has_wild) = self.plans[ri].body_pred_footprint();
                if has_wild || preds.iter().any(|p| changed_preds.contains(p)) {
                    touched = true;
                    break;
                }
                if !del_g0.is_empty() {
                    'head_chk: for hpat in &self.head_pats[ri] {
                        for &didx in del_g0 {
                            let cand = self.graph.triple(didx);
                            if let Ok(Some(_)) = unify_id_triple(
                                hpat,
                                cand,
                                self.plans[ri].vars.num_vars(),
                                &mut self.interner,
                                None,
                            ) {
                                touched = true;
                                break 'head_chk;
                            }
                        }
                    }
                }
            }
            if touched {
                s_min = Some(s_min.map_or(s_idx, |m| m.min(s_idx)));
            }
        }

        let before_derived: HashSet<IdTriple> = self
            .graph
            .iter_derived_indices()
            .map(|i| self.graph.triple(i))
            .collect();

        // 1. 前置全局极性同步（< s_min 层一视同仁）
        for &idx in del_g0 {
            self.retire_derived_or_ground(idx);
        }
        for &pidx in ins_promoted {
            self.unlink_dag_fact(pidx);
            self.proof_store.remove_fact(pidx);
            self.fact_stratum.remove(&pidx);
            self.graph.promote_to_ground(pidx);
        }
        for &it in ins_new {
            self.graph.insert_fact(it, true);
        }

        // 恢复任何不在 G0 的 DATA 块三元组
        let data_restore: Vec<u32> = self
            .data_facts
            .iter()
            .copied()
            .filter(|&df| !self.graph.is_alive_idx(df))
            .collect();
        for df in &data_restore {
            let t = self.graph.triple(*df);
            self.graph.insert_fact(t, false);
            self.fact_stratum.insert(*df, 0);
            if self.proof_store.len() < self.proof_limits.max_proof_steps {
                self.proof_store.insert(CompactDerivation {
                    conclusion_fact_idx: *df,
                    rule_index: None,
                    stratum: 0,
                    round: 0,
                    is_data_block: true,
                    bindings: Vec::new(),
                    positive_premises: Vec::new(),
                    negative_guards: Vec::new(),
                    filter_guards: Vec::new(),
                });
            }
        }
        if !data_restore.is_empty() {
            s_min = Some(0);
        }

        let stats = if let Some(start_s) = s_min {
            let drop_idxs: Vec<u32> = self
                .graph
                .iter_derived_indices()
                .filter(|&idx| {
                    !self.data_facts.contains(&idx)
                        && self.fact_stratum.get(&idx).copied().unwrap_or(0) >= start_s as u16
                })
                .collect();
            for idx in drop_idxs {
                self.retire_derived_or_ground(idx);
            }
            self.run_strata_from(start_s, true, fne)?
        } else {
            SrlRunStats::default()
        };

        let after_derived: HashSet<IdTriple> = self
            .graph
            .iter_derived_indices()
            .map(|i| self.graph.triple(i))
            .collect();
        Ok(SrlDeltaOutcome {
            retracted: before_derived.difference(&after_derived).count(),
            added: after_derived.difference(&before_derived).count(),
            used_mode: SrlIncrementalMode::StratifiedFallback,
            stats,
        })
    }

    fn clear_runtime_state(&mut self) {
        self.graph = SrlIdGraph::new(true);
        self.data_facts.clear();
        self.proof_store.records.clear();
        self.proof_store.by_fact.clear();
        self.dependents.clear();
        self.dag_premises.clear();
        self.fact_stratum.clear();
    }

    fn run_strata_from(
        &mut self,
        start_stratum: usize,
        skip_data_block: bool,
        fne: &dyn SrlFnEvaluator,
    ) -> Result<SrlRunStats, ReasonerError> {
        let mut cx = make_eval_cx(fne);
        let mut ge_log: Vec<(u32, SrlId)> = Vec::new();
        let mut dummy_truncated = false;

        if !skip_data_block {
            let d = instantiate_data(&self.ruleset, &mut cx)?;
            for t in d.iter() {
                let it = self.intern_triple_owned(&t.0, &t.1, &t.2)?;
                let was_ground = self
                    .graph
                    .fact_idx_if_alive(&it)
                    .is_some_and(|idx| self.graph.is_ground_idx(idx));
                if !was_ground {
                    let (fidx, became_alive) = self.graph.insert_fact(it, false);
                    self.data_facts.insert(fidx);
                    self.fact_stratum.insert(fidx, 0);
                    if became_alive {
                        ge_log.push((fidx, it.p));
                        if self.proof_store.len() < self.proof_limits.max_proof_steps {
                            self.proof_store.insert(CompactDerivation {
                                conclusion_fact_idx: fidx,
                                rule_index: None,
                                stratum: 0,
                                round: 0,
                                is_data_block: true,
                                bindings: Vec::new(),
                                positive_premises: Vec::new(),
                                negative_guards: Vec::new(),
                                filter_guards: Vec::new(),
                            });
                        }
                    }
                } else if let Some(fidx) = self.graph.fact_idx_if_alive(&it) {
                    // 记录此事实同属静态 DATA 块，日后删除 G0 时必须恢复进 gi
                    self.data_facts.insert(fidx);
                }
            }
        }

        let mut stats = SrlRunStats::default();
        let num_strata = self.strata.len();
        for stratum_idx in start_stratum..num_strata {
            let once_rules = self.strata[stratum_idx].once.clone();
            let gen_rules = self.strata[stratum_idx].general.clone();
            for ri in once_rules {
                let plan = &self.plans[ri];
                let items = eval_rule_from_seed(
                    plan,
                    IdSlotRow::empty(plan.vars.num_vars()),
                    &mut self.graph,
                    &mut self.interner,
                    None,
                    &self.proof_store,
                    &mut cx,
                    true,
                    None,
                )?;
                let mut edges: Vec<(u32, Vec<u32>)> = Vec::new();
                merge_id_outputs_with_dag(
                    items,
                    ri,
                    stratum_idx,
                    0,
                    &mut self.graph,
                    &mut ge_log,
                    &self.limits,
                    &mut self.proof_store,
                    &self.proof_limits,
                    &mut dummy_truncated,
                    true,
                    &plan.vars,
                    &mut |fidx, prems| edges.push((fidx, prems.to_vec())),
                )?;
                for (fidx, prems) in edges {
                    record_dag_edge(
                        &mut self.dependents,
                        &mut self.dag_premises,
                        &mut self.fact_stratum,
                        fidx,
                        stratum_idx as u16,
                        prems,
                    );
                }
            }

            let mut rule_cursor = vec![ge_log.len(); gen_rules.len()];
            let mut rounds: u32 = 0;
            loop {
                rounds += 1;
                if rounds > self.limits.max_rounds {
                    return Err(ReasonerError::QuotaExceeded {
                        what: "SRL do-while 迭代轮数",
                        actual: u64::from(rounds),
                        max: u64::from(self.limits.max_rounds),
                    });
                }
                let mut finished = true;
                for (pos, &ri) in gen_rules.iter().enumerate() {
                    let plan = &self.plans[ri];
                    if rounds == 1 {
                        let pre_merge_len = ge_log.len();
                        let items = eval_rule_from_seed(
                            plan,
                            IdSlotRow::empty(plan.vars.num_vars()),
                            &mut self.graph,
                            &mut self.interner,
                            None,
                            &self.proof_store,
                            &mut cx,
                            true,
                            None,
                        )?;
                        let mut edges: Vec<(u32, Vec<u32>)> = Vec::new();
                        let added = merge_id_outputs_with_dag(
                            items,
                            ri,
                            stratum_idx,
                            rounds,
                            &mut self.graph,
                            &mut ge_log,
                            &self.limits,
                            &mut self.proof_store,
                            &self.proof_limits,
                            &mut dummy_truncated,
                            true,
                            &plan.vars,
                            &mut |fidx, prems| edges.push((fidx, prems.to_vec())),
                        )?;
                        for (fidx, prems) in edges {
                            record_dag_edge(
                                &mut self.dependents,
                                &mut self.dag_premises,
                                &mut self.fact_stratum,
                                fidx,
                                stratum_idx as u16,
                                prems,
                            );
                        }
                        rule_cursor[pos] = pre_merge_len;
                        if !added.is_empty() {
                            finished = false;
                        }
                        continue;
                    }

                    if plan.body_ground_only || plan.total_pos_pats == 0 {
                        rule_cursor[pos] = ge_log.len();
                        continue;
                    }
                    let cursor_start = rule_cursor[pos];
                    if cursor_start >= ge_log.len() {
                        continue;
                    }
                    let has_hit = plan.has_wildcard_pos_pred
                        || ge_log[cursor_start..]
                            .iter()
                            .any(|&(_, pr)| plan.pos_pred_ids.contains(&pr));
                    if !has_hit {
                        rule_cursor[pos] = ge_log.len();
                        continue;
                    }

                    let pre_merge_len = ge_log.len();
                    let mut rule_items = Vec::new();
                    let mut pat_offset = 0usize;
                    for seg in &plan.segments {
                        if let IdSegment::Bgp(pats) = seg {
                            for (local_i, pat) in pats.iter().enumerate() {
                                let d_idxs: Vec<u32> = match pat.p {
                                    super::id_eval::IdPatTerm::Const(c) => ge_log
                                        [cursor_start..pre_merge_len]
                                        .iter()
                                        .filter_map(|&(fidx, pr)| (pr == c).then_some(fidx))
                                        .collect(),
                                    _ => ge_log[cursor_start..pre_merge_len]
                                        .iter()
                                        .map(|&(fidx, _)| fidx)
                                        .collect(),
                                };
                                if !d_idxs.is_empty() {
                                    rule_items.extend(eval_rule_from_seed(
                                        plan,
                                        IdSlotRow::empty(plan.vars.num_vars()),
                                        &mut self.graph,
                                        &mut self.interner,
                                        None,
                                        &self.proof_store,
                                        &mut cx,
                                        true,
                                        Some((pat_offset + local_i, &d_idxs)),
                                    )?);
                                }
                            }
                            pat_offset += pats.len();
                        }
                    }
                    let mut edges: Vec<(u32, Vec<u32>)> = Vec::new();
                    let added = merge_id_outputs_with_dag(
                        rule_items,
                        ri,
                        stratum_idx,
                        rounds,
                        &mut self.graph,
                        &mut ge_log,
                        &self.limits,
                        &mut self.proof_store,
                        &self.proof_limits,
                        &mut dummy_truncated,
                        true,
                        &plan.vars,
                        &mut |fidx, prems| edges.push((fidx, prems.to_vec())),
                    )?;
                    for (fidx, prems) in edges {
                        record_dag_edge(
                            &mut self.dependents,
                            &mut self.dag_premises,
                            &mut self.fact_stratum,
                            fidx,
                            stratum_idx as u16,
                            prems,
                        );
                    }
                    rule_cursor[pos] = pre_merge_len;
                    if !added.is_empty() {
                        finished = false;
                    }
                }
                if finished {
                    break;
                }
            }
            stats.rounds = stats.rounds.saturating_add(rounds);
        }
        Ok(stats)
    }

    fn propagate_frontier_semi_naive(
        &mut self,
        mut frontier: Vec<(u32, SrlId)>,
        cx: &mut EvalCx,
    ) -> Result<SrlRunStats, ReasonerError> {
        let mut stats = SrlRunStats::default();
        let mut dummy_truncated = false;
        if frontier.is_empty() {
            return Ok(stats);
        }

        let num_strata = self.strata.len();
        for stratum_idx in 0..num_strata {
            let once_rules = self.strata[stratum_idx].once.clone();
            let gen_rules = self.strata[stratum_idx].general.clone();

            // `st.once` 在同层无自递归正体依赖，只需在 frontier 上以 cursor=0 执行一次 delta 扫描
            for ri in once_rules {
                self.eval_frontier_rule(
                    ri,
                    stratum_idx,
                    0,
                    0,
                    &mut frontier,
                    cx,
                    &mut dummy_truncated,
                )?;
            }

            let mut rule_cursor = vec![0usize; gen_rules.len()];
            let mut rounds: u32 = 0;
            loop {
                rounds += 1;
                if rounds > self.limits.max_rounds {
                    return Err(ReasonerError::QuotaExceeded {
                        what: "SRL do-while 迭代轮数",
                        actual: u64::from(rounds),
                        max: u64::from(self.limits.max_rounds),
                    });
                }
                let mut finished = true;
                for (pos, &ri) in gen_rules.iter().enumerate() {
                    let plan = &self.plans[ri];
                    if rounds >= 2 && (plan.body_ground_only || plan.total_pos_pats == 0) {
                        rule_cursor[pos] = frontier.len();
                        continue;
                    }
                    let cursor_start = rule_cursor[pos];
                    let (next_cursor, any_added) = self.eval_frontier_rule(
                        ri,
                        stratum_idx,
                        rounds,
                        cursor_start,
                        &mut frontier,
                        cx,
                        &mut dummy_truncated,
                    )?;
                    rule_cursor[pos] = next_cursor;
                    if any_added {
                        finished = false;
                    }
                }
                if finished {
                    break;
                }
            }
            stats.rounds = stats.rounds.saturating_add(rounds);
        }
        Ok(stats)
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_frontier_rule(
        &mut self,
        ri: usize,
        stratum_idx: usize,
        rounds: u32,
        cursor_start: usize,
        frontier: &mut Vec<(u32, SrlId)>,
        cx: &mut EvalCx,
        dummy_truncated: &mut bool,
    ) -> Result<(usize, bool), ReasonerError> {
        let plan = &self.plans[ri];
        if plan.total_pos_pats == 0 {
            if rounds > 1 {
                return Ok((frontier.len(), false));
            }
            let pre_merge_len = frontier.len();
            let items = eval_rule_from_seed(
                plan,
                IdSlotRow::empty(plan.vars.num_vars()),
                &mut self.graph,
                &mut self.interner,
                None,
                &self.proof_store,
                cx,
                true,
                None,
            )?;
            let mut edges: Vec<(u32, Vec<u32>)> = Vec::new();
            let added = merge_id_outputs_with_dag(
                items,
                ri,
                stratum_idx,
                rounds,
                &mut self.graph,
                frontier,
                &self.limits,
                &mut self.proof_store,
                &self.proof_limits,
                dummy_truncated,
                true,
                &plan.vars,
                &mut |fidx, prems| edges.push((fidx, prems.to_vec())),
            )?;
            for (fidx, prems) in edges {
                record_dag_edge(
                    &mut self.dependents,
                    &mut self.dag_premises,
                    &mut self.fact_stratum,
                    fidx,
                    stratum_idx as u16,
                    prems,
                );
            }
            return Ok((pre_merge_len, !added.is_empty()));
        }

        if cursor_start >= frontier.len() {
            return Ok((cursor_start, false));
        }
        let has_hit = plan.has_wildcard_pos_pred
            || frontier[cursor_start..]
                .iter()
                .any(|&(_, pr)| plan.pos_pred_ids.contains(&pr));
        if !has_hit {
            return Ok((frontier.len(), false));
        }

        let pre_merge_len = frontier.len();
        let mut rule_items = Vec::new();
        let mut pat_offset = 0usize;
        for seg in &plan.segments {
            if let IdSegment::Bgp(pats) = seg {
                for (local_i, pat) in pats.iter().enumerate() {
                    let d_idxs: Vec<u32> = frontier[cursor_start..pre_merge_len]
                        .iter()
                        .filter_map(|&(fidx, pr)| {
                            if plan.body_ground_only && !self.graph.is_ground_idx(fidx) {
                                return None;
                            }
                            let pred_ok = match pat.p {
                                super::id_eval::IdPatTerm::Const(c) => pr == c,
                                _ => true,
                            };
                            pred_ok.then_some(fidx)
                        })
                        .collect();
                    if !d_idxs.is_empty() {
                        rule_items.extend(eval_rule_from_seed(
                            plan,
                            IdSlotRow::empty(plan.vars.num_vars()),
                            &mut self.graph,
                            &mut self.interner,
                            None,
                            &self.proof_store,
                            cx,
                            true,
                            Some((pat_offset + local_i, &d_idxs)),
                        )?);
                    }
                }
                pat_offset += pats.len();
            }
        }
        let mut edges: Vec<(u32, Vec<u32>)> = Vec::new();
        let added = merge_id_outputs_with_dag(
            rule_items,
            ri,
            stratum_idx,
            rounds,
            &mut self.graph,
            frontier,
            &self.limits,
            &mut self.proof_store,
            &self.proof_limits,
            dummy_truncated,
            true,
            &plan.vars,
            &mut |fidx, prems| edges.push((fidx, prems.to_vec())),
        )?;
        for (fidx, prems) in edges {
            record_dag_edge(
                &mut self.dependents,
                &mut self.dag_premises,
                &mut self.fact_stratum,
                fidx,
                stratum_idx as u16,
                prems,
            );
        }
        Ok((pre_merge_len, !added.is_empty()))
    }

    #[allow(dead_code)]
    fn record_dag_fact(&mut self, fidx: u32, stratum: u16, prems: Vec<u32>) {
        record_dag_edge(
            &mut self.dependents,
            &mut self.dag_premises,
            &mut self.fact_stratum,
            fidx,
            stratum,
            prems,
        );
    }

    fn unlink_dag_fact(&mut self, fidx: u32) {
        if let Some(old_prems) = self.dag_premises.remove(&fidx) {
            for p in old_prems {
                if let Some(deps) = self.dependents.get_mut(&p) {
                    deps.remove(&fidx);
                    if deps.is_empty() {
                        self.dependents.remove(&p);
                    }
                }
            }
        }
    }

    fn retire_derived_or_ground(&mut self, idx: u32) {
        self.unlink_dag_fact(idx);
        self.proof_store.remove_fact(idx);
        self.fact_stratum.remove(&idx);
        self.graph.deactivate_fact(idx);
    }

    fn intern_triple_owned(
        &mut self,
        s: &Term,
        p: &NamedNode,
        o: &Term,
    ) -> Result<IdTriple, ReasonerError> {
        let sid = self.interner.intern_term(s, None)?;
        let pid = self
            .interner
            .intern_term(&Term::NamedNode(p.clone()), None)?;
        let oid = self.interner.intern_term(o, None)?;
        Ok(IdTriple {
            s: sid,
            p: pid,
            o: oid,
        })
    }

    fn try_lookup_triple(&mut self, t: &SrlTriple) -> Result<Option<IdTriple>, ReasonerError> {
        let Some(sid) = self.interner.try_lookup_term(&t.0, None)? else {
            return Ok(None);
        };
        let Some(pid) = self
            .interner
            .try_lookup_term(&Term::NamedNode(t.1.clone()), None)?
        else {
            return Ok(None);
        };
        let Some(oid) = self.interner.try_lookup_term(&t.2, None)? else {
            return Ok(None);
        };
        Ok(Some(IdTriple {
            s: sid,
            p: pid,
            o: oid,
        }))
    }
}

fn record_dag_edge(
    dependents: &mut HashMap<u32, HashSet<u32>>,
    dag_premises: &mut HashMap<u32, Vec<u32>>,
    fact_stratum: &mut HashMap<u32, u16>,
    fidx: u32,
    stratum: u16,
    prems: Vec<u32>,
) {
    fact_stratum.insert(fidx, stratum);
    for &p in &prems {
        dependents.entry(p).or_default().insert(fidx);
    }
    dag_premises.insert(fidx, prems);
}

fn make_eval_cx(fne: &dyn SrlFnEvaluator) -> EvalCx<'_> {
    EvalCx {
        fne,
        now: Term::Literal(Literal {
            lexical: DateTime::now_utc().to_lexical(),
            datatype: Some(NamedNode::new(XSD_DATETIME)),
            lang: None,
            dir: None,
        }),
        bnode_serial: 0,
    }
}
