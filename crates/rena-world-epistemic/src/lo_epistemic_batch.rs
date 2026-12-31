//! Living Ontology v2 `OP1 EpistemicOp` 批处理快照索引（跨多视角单次建索引、非隔离态零分配计数）。
//!
//! 设计约束：与原 `project_lo_epistemic_view_at_cursor` 逐字段 100% 语义等价：
//! - 单次全图扫描合并共享 `reifies_map` / `belief_nodes` / `reifier_cursors` / `hidden_director_nodes`；
//! - `collect_visible_triples == false` 且无三元组级策略时零 `JsonTripleTerm` 分配计数；
//! - 存在三元组级策略（含 `delivered_triples_for`）时精准去重计数，绝不因重叠虚增 `visible_triple_count`。

use crate::lo_epistemic_op::{
    build_epistemic_gaps, evaluate_hub_guard, is_cancelled, parse_u64_lit, quad_to_json,
    term_id_cow, triple_term_to_json, HubGuardDecision, LoEpistemicProjection,
};
use crate::lo_epistemic_policy::{
    is_cognition_meta_pred, is_sys_quad, is_world_retracted, is_world_truth_pred,
    LoEpistemicPolicy, VisibilityCtx,
};
use crate::view_helpers::parse_rmeta_truth4;
use rena_lo_spi::{
    EpistemicStageOutput, ExposureFanoutCapEntry, JsonTripleTerm, LoError, LoResult, MetaBindings,
    Truth4, RMETA_BELIEF, RMETA_BRIDGEABLE, RMETA_CURSOR, RMETA_EPOCH, RMETA_HOLDER,
    RMETA_MAX_FANOUT, RMETA_OPEN, RMETA_RULE, RMETA_RULE_SET, RMETA_TRUTH_VALUE, RMETA_VALID_FROM,
    RMETA_VALID_UNTIL,
};
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{RDF_REIFIES, RDF_TYPE};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::AtomicBool;

const CANCEL_CHECK_INTERVAL: usize = 1024;

type WindowMap = HashMap<JsonTripleTerm, Vec<(Option<u64>, Option<u64>)>>;

/// 针对单个只读快照与固定 `query_cursor` 预建的 `OP1` 批处理认知索引
pub struct LoEpistemicGraphIndex {
    subject_types: HashMap<String, Vec<String>>,
    world_truths: HashMap<JsonTripleTerm, Truth4>,
    belief_nodes: HashSet<String>,
    belief_holder: HashMap<String, String>,
    belief_truth: HashMap<String, Truth4>,
    belief_valid_from: HashMap<String, u64>,
    belief_valid_until: HashMap<String, u64>,
    reifier_cursors: HashMap<String, u64>,
    beliefs_by_holder: HashMap<String, Vec<String>>,
    direct_peers_by_actor: HashMap<String, HashSet<String>>,
    hub_members: HashMap<(String, String), HashSet<String>>,
    hubs_by_member: HashMap<String, Vec<(String, String)>>,
    localized_subjects: HashSet<String>,
    runtime_bindings: MetaBindings,
    policy: LoEpistemicPolicy,
    canonical_fact_targets: HashSet<JsonTripleTerm>,
    unique_visible_candidates: Vec<usize>,
    query_cursor: Option<u64>,
}

impl LoEpistemicGraphIndex {
    /// 对快照四元组执行单次全图扫描，构建跨视角共享 `OP1` 索引与认知策略
    pub fn build(
        quads: &[Quad],
        bindings: &MetaBindings,
        query_cursor: Option<u64>,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<Self> {
        let mut subject_types: HashMap<String, Vec<String>> = HashMap::new();
        let mut world_truths: HashMap<JsonTripleTerm, Truth4> = HashMap::new();
        let mut reifier_world_truths: HashMap<String, Truth4> = HashMap::new();
        let mut belief_nodes: HashSet<String> = HashSet::new();
        let mut hidden_director_nodes: HashSet<String> = HashSet::new();
        let mut reifies_map: HashMap<String, JsonTripleTerm> = HashMap::new();
        let mut reifier_has_meta: HashSet<String> = HashSet::new();
        let mut cog_meta_quads: Vec<usize> = Vec::new();
        let mut belief_holder: HashMap<String, String> = HashMap::new();
        let mut belief_truth: HashMap<String, Truth4> = HashMap::new();
        let mut belief_valid_from: HashMap<String, u64> = HashMap::new();
        let mut belief_valid_until: HashMap<String, u64> = HashMap::new();
        let mut reifier_cursors: HashMap<String, u64> = HashMap::new();
        let mut raw_direct_edges: Vec<(JsonTripleTerm, String, String)> = Vec::new();
        let mut raw_hub_edges: Vec<(JsonTripleTerm, String, String, String)> = Vec::new();
        let mut runtime_bindings = bindings.clone();

        for (idx, q) in quads.iter().enumerate() {
            if idx % CANCEL_CHECK_INTERVAL == 0 && is_cancelled(cancel) {
                return Err(LoError::Cancelled);
            }
            let p = q.p.0.as_str();
            if p == RDF_TYPE {
                if let Term::NamedNode(on) = &q.o {
                    let s_str = term_id_cow(&q.s).into_owned();
                    let ot = on.0.as_str();
                    subject_types
                        .entry(s_str.clone())
                        .or_default()
                        .push(on.0.clone());
                    if ot == RMETA_BELIEF {
                        belief_nodes.insert(s_str);
                    } else if matches!(ot, RMETA_OPEN | RMETA_RULE | RMETA_RULE_SET | RMETA_EPOCH) {
                        hidden_director_nodes.insert(s_str);
                    }
                }
            } else if p == RMETA_MAX_FANOUT {
                if let Term::Literal(l) = &q.o {
                    if let Ok(v) = l.lexical.trim().parse::<usize>() {
                        runtime_bindings
                            .explicit_max_fanout
                            .insert(term_id_cow(&q.s).into_owned(), v);
                    }
                }
            } else if p == RMETA_BRIDGEABLE {
                if let Term::Literal(l) = &q.o {
                    if matches!(
                        l.lexical.trim().to_ascii_lowercase().as_str(),
                        "false" | "0"
                    ) {
                        runtime_bindings
                            .unbridgeable_iris
                            .insert(term_id_cow(&q.s).into_owned());
                    }
                }
            } else if p == RDF_REIFIES {
                if let Term::Triple(tt) = &q.o {
                    reifies_map.insert(term_id_cow(&q.s).into_owned(), triple_term_to_json(tt));
                }
            } else if p == RMETA_HOLDER {
                if let Term::NamedNode(on) = &q.o {
                    belief_holder.insert(term_id_cow(&q.s).into_owned(), on.0.clone());
                }
            } else if p == RMETA_TRUTH_VALUE {
                if let Some(t4) = parse_rmeta_truth4(&q.o) {
                    belief_truth.insert(term_id_cow(&q.s).into_owned(), t4);
                }
            } else if is_world_truth_pred(p) {
                if let Some(t4) = parse_rmeta_truth4(&q.o) {
                    if let Term::Triple(tt) = &q.s {
                        let jt = triple_term_to_json(tt);
                        world_truths
                            .entry(jt)
                            .and_modify(|cur| *cur = cur.join(t4))
                            .or_insert(t4);
                    } else {
                        let s_str = term_id_cow(&q.s).into_owned();
                        reifier_has_meta.insert(s_str.clone());
                        reifier_world_truths
                            .entry(s_str)
                            .and_modify(|cur| *cur = cur.join(t4))
                            .or_insert(t4);
                    }
                } else if !matches!(&q.s, Term::Triple(_)) {
                    reifier_has_meta.insert(term_id_cow(&q.s).into_owned());
                }
            } else if p == RMETA_VALID_FROM {
                if let Some(v) = parse_u64_lit(&q.o) {
                    belief_valid_from.insert(term_id_cow(&q.s).into_owned(), v);
                }
            } else if p == RMETA_VALID_UNTIL {
                if let Some(v) = parse_u64_lit(&q.o) {
                    belief_valid_until.insert(term_id_cow(&q.s).into_owned(), v);
                }
            } else if p == RMETA_CURSOR {
                if let Some(c) = parse_u64_lit(&q.o) {
                    reifier_cursors.insert(term_id_cow(&q.s).into_owned(), c);
                }
            } else if is_cognition_meta_pred(p) {
                reifier_has_meta.insert(term_id_cow(&q.s).into_owned());
                cog_meta_quads.push(idx);
            } else if runtime_bindings.channel_props.contains(p) {
                if let Term::NamedNode(on) = &q.o {
                    let s_str = term_id_cow(&q.s).into_owned();
                    raw_direct_edges.push((quad_to_json(q), s_str, on.0.clone()));
                }
            } else if runtime_bindings.copresence_props.contains(p)
                || runtime_bindings.membership_props.contains(p)
            {
                if let Term::NamedNode(on) = &q.o {
                    let s_str = term_id_cow(&q.s).into_owned();
                    raw_hub_edges.push((quad_to_json(q), on.0.clone(), p.to_string(), s_str));
                }
            }
        }

        for (reifier_id, &wt) in &reifier_world_truths {
            if let Some(triple) = reifies_map.get(reifier_id) {
                world_truths
                    .entry(triple.clone())
                    .and_modify(|cur| *cur = cur.join(wt))
                    .or_insert(wt);
            }
        }

        let mut beliefs_by_holder: HashMap<String, Vec<String>> = HashMap::new();
        let mut belief_target_set: HashSet<JsonTripleTerm> = HashSet::new();
        let mut belief_target_preds: HashSet<&str> = HashSet::new();
        for b_iri in &belief_nodes {
            if let Some(holder) = belief_holder.get(b_iri) {
                beliefs_by_holder
                    .entry(holder.clone())
                    .or_default()
                    .push(b_iri.clone());
            }
            if let Some(jt) = reifies_map.get(b_iri) {
                belief_target_set.insert(jt.clone());
            }
        }
        for jt in &belief_target_set {
            belief_target_preds.insert(jt.p.as_str());
        }

        let mut window_targets: HashSet<&JsonTripleTerm> = HashSet::with_capacity(
            raw_direct_edges.len() + raw_hub_edges.len() + belief_target_set.len(),
        );
        for (jt, _, _) in &raw_direct_edges {
            window_targets.insert(jt);
        }
        for (jt, _, _, _) in &raw_hub_edges {
            window_targets.insert(jt);
        }
        for jt in &belief_target_set {
            window_targets.insert(jt);
        }

        let mut triple_windows: WindowMap = HashMap::new();
        if query_cursor.is_some() && !window_targets.is_empty() {
            for (r_id, jt) in &reifies_map {
                if belief_nodes.contains(r_id) || !window_targets.contains(jt) {
                    continue;
                }
                let vf = belief_valid_from
                    .get(r_id)
                    .or_else(|| reifier_cursors.get(r_id))
                    .copied();
                let vu = belief_valid_until.get(r_id).copied();
                if vf.is_some() || vu.is_some() {
                    triple_windows.entry(jt.clone()).or_default().push((vf, vu));
                }
            }
        }

        let edge_active = |jt: &JsonTripleTerm| -> bool {
            if !world_truths.is_empty() && is_world_retracted(world_truths.get(jt)) {
                return false;
            }
            match query_cursor {
                Some(qc) if !triple_windows.is_empty() => triple_windows.get(jt).is_none_or(|ws| {
                    ws.iter()
                        .any(|&(vf, vu)| vf.is_none_or(|f| qc >= f) && vu.is_none_or(|u| qc < u))
                }),
                _ => true,
            }
        };

        let mut direct_peers_by_actor: HashMap<String, HashSet<String>> = HashMap::new();
        for (jt, s_iri, o_iri) in &raw_direct_edges {
            if edge_active(jt) {
                if s_iri == o_iri {
                    direct_peers_by_actor
                        .entry(s_iri.clone())
                        .or_default()
                        .insert(o_iri.clone());
                } else {
                    direct_peers_by_actor
                        .entry(s_iri.clone())
                        .or_default()
                        .insert(o_iri.clone());
                    direct_peers_by_actor
                        .entry(o_iri.clone())
                        .or_default()
                        .insert(s_iri.clone());
                }
            }
        }

        let mut localized_subjects: HashSet<String> = HashSet::new();
        let mut hub_members: HashMap<(String, String), HashSet<String>> = HashMap::new();
        for (jt, hub_iri, prop_iri, member_iri) in &raw_hub_edges {
            if edge_active(jt) {
                localized_subjects.insert(member_iri.clone());
                hub_members
                    .entry((hub_iri.clone(), prop_iri.clone()))
                    .or_default()
                    .insert(member_iri.clone());
            }
        }

        let mut hubs_by_member: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (hub_key, members) in &hub_members {
            for m in members {
                hubs_by_member
                    .entry(m.clone())
                    .or_default()
                    .push(hub_key.clone());
            }
        }

        let policy = LoEpistemicPolicy::from_pass1(
            quads,
            &belief_nodes,
            reifies_map,
            &reifier_cursors,
            &reifier_has_meta,
            hidden_director_nodes,
            &cog_meta_quads,
        );

        let world_truth_preds: HashSet<&str> =
            world_truths.keys().map(|jt| jt.p.as_str()).collect();
        let mut seen_spo: HashSet<(&Term, &str, &Term)> = HashSet::with_capacity(quads.len());
        let mut unique_visible_candidates: Vec<usize> = Vec::with_capacity(quads.len());
        let mut canonical_fact_targets: HashSet<JsonTripleTerm> = HashSet::new();

        for (idx, q) in quads.iter().enumerate() {
            if idx % CANCEL_CHECK_INTERVAL == 0 && is_cancelled(cancel) {
                return Err(LoError::Cancelled);
            }
            let p = q.p.0.as_str();
            if !seen_spo.insert((&q.s, p, &q.o)) {
                continue;
            }
            let may_retracted = !world_truth_preds.is_empty() && world_truth_preds.contains(p);
            let may_belief_target =
                !belief_target_preds.is_empty() && belief_target_preds.contains(p);
            let mut jt_cache: Option<JsonTripleTerm> = None;
            if may_retracted {
                let jt = quad_to_json(q);
                if is_world_retracted(world_truths.get(&jt)) {
                    continue;
                }
                jt_cache = Some(jt);
            }
            if may_belief_target && !is_sys_quad(q) {
                let s_key = term_id_cow(&q.s);
                if policy.is_canonical_fact_quad(q, s_key.as_ref(), &belief_nodes) {
                    let jt = jt_cache.take().unwrap_or_else(|| quad_to_json(q));
                    if !world_truths.contains_key(&jt)
                        && belief_target_set.contains(&jt)
                        && edge_active(&jt)
                    {
                        canonical_fact_targets.insert(jt);
                    }
                }
            }
            unique_visible_candidates.push(idx);
        }

        Ok(Self {
            subject_types,
            world_truths,
            belief_nodes,
            belief_holder,
            belief_truth,
            belief_valid_from,
            belief_valid_until,
            reifier_cursors,
            beliefs_by_holder,
            direct_peers_by_actor,
            hub_members,
            hubs_by_member,
            localized_subjects,
            runtime_bindings,
            policy,
            canonical_fact_targets,
            unique_visible_candidates,
            query_cursor,
        })
    }

    /// 针对单个视角执行投影；`collect_visible_triples == false` 时避免分配/排序全图 `JsonTripleTerm`
    pub fn project_perspective(
        &self,
        quads: &[Quad],
        perspective_iri: &str,
        include_world_gaps: bool,
        collect_visible_triples: bool,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<LoEpistemicProjection> {
        let mut exposed_peers: BTreeSet<String> = self
            .direct_peers_by_actor
            .get(perspective_iri)
            .into_iter()
            .flat_map(|s| s.iter())
            .filter(|peer| !self.policy.is_subject_private_for(peer, perspective_iri))
            .cloned()
            .collect();

        let mut capped_entries: Vec<ExposureFanoutCapEntry> = Vec::new();
        if let Some(hub_keys) = self.hubs_by_member.get(perspective_iri) {
            for hub_key in hub_keys {
                let (hub_iri, prop_iri) = hub_key;
                let Some(members) = self.hub_members.get(hub_key) else {
                    continue;
                };
                let types = self
                    .subject_types
                    .get(hub_iri)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                match evaluate_hub_guard(&self.runtime_bindings, hub_iri, types, members.len()) {
                    HubGuardDecision::Allow => {
                        for m in members {
                            if m != perspective_iri
                                && !self.policy.is_subject_private_for(m, perspective_iri)
                            {
                                exposed_peers.insert(m.clone());
                            }
                        }
                    }
                    HubGuardDecision::BlockedUnbridgeable => {}
                    HubGuardDecision::CappedFanout {
                        observed_fanout,
                        max_fanout,
                    } => {
                        capped_entries.push(ExposureFanoutCapEntry {
                            hub_iri: hub_iri.clone(),
                            property_iri: prop_iri.clone(),
                            observed_fanout,
                            max_fanout,
                        });
                    }
                }
            }
        }
        capped_entries.sort_by(|a, b| {
            a.hub_iri
                .cmp(&b.hub_iri)
                .then_with(|| a.property_iri.cmp(&b.property_iri))
        });

        let mut belief_truths: BTreeMap<JsonTripleTerm, Truth4> = BTreeMap::new();
        if let Some(holder_beliefs) = self.beliefs_by_holder.get(perspective_iri) {
            let reifies = self.policy.reifies_map();
            for b_iri in holder_beliefs {
                if let Some(qc) = self.query_cursor {
                    let eff_from = self
                        .belief_valid_from
                        .get(b_iri)
                        .or_else(|| self.reifier_cursors.get(b_iri))
                        .copied();
                    if eff_from.is_some_and(|vf| qc < vf)
                        || self
                            .belief_valid_until
                            .get(b_iri)
                            .is_some_and(|&vu| qc >= vu)
                    {
                        continue;
                    }
                }
                let (Some(triple), Some(&tv)) = (reifies.get(b_iri), self.belief_truth.get(b_iri))
                else {
                    continue;
                };
                belief_truths
                    .entry(triple.clone())
                    .and_modify(|cur| *cur = cur.join(tv))
                    .or_insert(tv);
            }
        }

        let vis_ctx = VisibilityCtx {
            perspective_iri,
            exposed_peers: &exposed_peers,
            localized_subjects: &self.localized_subjects,
            belief_nodes: &self.belief_nodes,
            belief_holder: &self.belief_holder,
            world_truths: &self.world_truths,
            query_cursor: self.query_cursor,
        };

        let has_triple_policy = self.policy.has_triple_level_policy();
        let mut reifier_cache: HashMap<&str, bool> = HashMap::new();
        let use_cache = !self.policy.reifies_map().is_empty();
        let mut visible_triples = Vec::new();
        let mut visible_triple_count = 0usize;

        if collect_visible_triples {
            for (step, &idx) in self.unique_visible_candidates.iter().enumerate() {
                if step % CANCEL_CHECK_INTERVAL == 0 && is_cancelled(cancel) {
                    return Err(LoError::Cancelled);
                }
                let q = &quads[idx];
                let s_key = term_id_cow(&q.s);
                let cache = use_cache.then_some(&mut reifier_cache);
                let fast = if has_triple_policy {
                    None
                } else {
                    self.policy
                        .is_quad_visible_opt(q, &s_key, None, &vis_ctx, cache)
                };
                match fast {
                    Some(false) => continue,
                    Some(true) => visible_triples.push(quad_to_json(q)),
                    None => {
                        let jt = quad_to_json(q);
                        let cache = use_cache.then_some(&mut reifier_cache);
                        if self
                            .policy
                            .is_quad_visible_opt(q, &s_key, Some(&jt), &vis_ctx, cache)
                            .unwrap_or(false)
                        {
                            visible_triples.push(jt);
                        }
                    }
                }
            }
            if has_triple_policy {
                visible_triples.extend(self.policy.delivered_triples_for(
                    perspective_iri,
                    self.query_cursor,
                    &self.world_truths,
                ));
            }
            visible_triples.sort();
            visible_triples.dedup();
            visible_triple_count = visible_triples.len();
        } else if !has_triple_policy {
            for (step, &idx) in self.unique_visible_candidates.iter().enumerate() {
                if step % CANCEL_CHECK_INTERVAL == 0 && is_cancelled(cancel) {
                    return Err(LoError::Cancelled);
                }
                let q = &quads[idx];
                let s_key = term_id_cow(&q.s);
                let cache = use_cache.then_some(&mut reifier_cache);
                let visible = self
                    .policy
                    .is_quad_visible_opt(q, &s_key, None, &vis_ctx, cache)
                    .unwrap_or_else(|| {
                        let jt = quad_to_json(q);
                        let cache = use_cache.then_some(&mut reifier_cache);
                        self.policy
                            .is_quad_visible_opt(q, &s_key, Some(&jt), &vis_ctx, cache)
                            .unwrap_or(false)
                    });
                if visible {
                    visible_triple_count += 1;
                }
            }
        } else {
            let mut seen_visible: HashSet<JsonTripleTerm> = HashSet::new();
            for (step, &idx) in self.unique_visible_candidates.iter().enumerate() {
                if step % CANCEL_CHECK_INTERVAL == 0 && is_cancelled(cancel) {
                    return Err(LoError::Cancelled);
                }
                let q = &quads[idx];
                let s_key = term_id_cow(&q.s);
                let jt = quad_to_json(q);
                let cache = use_cache.then_some(&mut reifier_cache);
                if self
                    .policy
                    .is_quad_visible_opt(q, &s_key, Some(&jt), &vis_ctx, cache)
                    .unwrap_or(false)
                {
                    seen_visible.insert(jt);
                }
            }
            for jt in self.policy.delivered_triples_for(
                perspective_iri,
                self.query_cursor,
                &self.world_truths,
            ) {
                seen_visible.insert(jt);
            }
            visible_triple_count = seen_visible.len();
        }

        let gaps = if include_world_gaps {
            build_epistemic_gaps(
                perspective_iri,
                &belief_truths,
                &self.world_truths,
                &self.canonical_fact_targets,
            )
        } else {
            Vec::new()
        };

        let stage_output = EpistemicStageOutput {
            perspective_iri: perspective_iri.to_string(),
            visible_triple_count,
            exposure_fanout_capped: capped_entries,
        };

        Ok(LoEpistemicProjection {
            perspective_iri: perspective_iri.to_string(),
            exposed_peers,
            visible_triples,
            belief_truths,
            gaps,
            stage_output,
        })
    }
}
