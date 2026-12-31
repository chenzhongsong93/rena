//! `OP1 EpistemicLens` 双命名空间认知策略、Fail-Closed 可见性过滤与受限有效图物化（`BUG-LO-05` / `T-FINAL-05`）。

use crate::lo_epistemic_op::{
    json_term_id, named_or_blank_id, parse_visibility_tier, term_id_cow, triple_term_to_json,
    LoEpistemicProjection,
};
pub(crate) use crate::view_helpers::{
    is_cannot_observe_pred, is_cognition_meta_pred, is_sys_quad, is_visibility_pred,
    is_visible_to_pred, is_world_retracted, is_world_truth_pred,
};
pub use crate::view_helpers::{
    COG_HTTPS_CANNOT_OBSERVE, COG_HTTPS_OBSERVABLE_BY, COG_HTTPS_VISIBILITY, COG_HTTPS_VISIBLE_TO,
    COG_HTTPS_WORLD_TRUTH,
};
use rena_lo_spi::{JsonTerm, JsonTripleTerm, Truth4};
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::{BTreeSet, HashMap, HashSet};

const MAX_TERM_NEST_DEPTH: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VisibilityTier {
    Public,
    Exposed,
    Private,
}

#[derive(Debug, Clone, Default)]
struct DeliveryGrant {
    timeless: bool,
    earliest_cursor: Option<u64>,
}

impl DeliveryGrant {
    fn record(&mut self, delivery_cursor: Option<u64>) {
        match delivery_cursor {
            None => self.timeless = true,
            Some(c) => {
                self.earliest_cursor = Some(match self.earliest_cursor {
                    Some(prev) => prev.min(c),
                    None => c,
                });
            }
        }
    }

    fn is_active_at(&self, query_cursor: Option<u64>) -> bool {
        if self.timeless {
            return true;
        }
        match (self.earliest_cursor, query_cursor) {
            (Some(dc), Some(qc)) => dc <= qc,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct VisibilityCtx<'a> {
    pub perspective_iri: &'a str,
    pub exposed_peers: &'a BTreeSet<String>,
    pub localized_subjects: &'a HashSet<String>,
    pub belief_nodes: &'a HashSet<String>,
    pub belief_holder: &'a HashMap<String, String>,
    pub world_truths: &'a HashMap<JsonTripleTerm, Truth4>,
    pub query_cursor: Option<u64>,
}

#[derive(Debug, Default)]
pub(crate) struct LoEpistemicPolicy {
    subject_tiers: HashMap<String, VisibilityTier>,
    subject_visible_to: HashMap<String, HashSet<String>>,
    subject_cannot_observe: HashMap<String, HashSet<String>>,
    triple_tiers: HashMap<JsonTripleTerm, VisibilityTier>,
    triple_deliveries: HashMap<(JsonTripleTerm, String), DeliveryGrant>,
    restricted_triples: HashSet<JsonTripleTerm>,
    triple_cannot_observe: HashMap<JsonTripleTerm, HashSet<String>>,
    reifies_map: HashMap<String, JsonTripleTerm>,
    pub(crate) hidden_meta_reifiers: HashSet<String>,
    hidden_director_nodes: HashSet<String>,
}

impl LoEpistemicPolicy {
    pub(crate) fn from_pass1(
        quads: &[Quad],
        belief_nodes: &HashSet<String>,
        reifies_map: HashMap<String, JsonTripleTerm>,
        reifier_cursors: &HashMap<String, u64>,
        reifier_has_meta: &HashSet<String>,
        hidden_director_nodes: HashSet<String>,
        cog_meta_quads: &[usize],
    ) -> Self {
        let mut policy = Self {
            reifies_map,
            hidden_director_nodes,
            ..Self::default()
        };

        if !reifier_has_meta.is_empty() && !policy.reifies_map.is_empty() {
            for r_id in reifier_has_meta {
                if policy.reifies_map.contains_key(r_id) && !belief_nodes.contains(r_id) {
                    policy.hidden_meta_reifiers.insert(r_id.clone());
                }
            }
        }

        for &idx in cog_meta_quads {
            let q = &quads[idx];
            let p = q.p.0.as_str();
            let s_cow = term_id_cow(&q.s);
            let s_ref = s_cow.as_ref();
            let is_belief = belief_nodes.contains(s_ref);
            let target_triple = match &q.s {
                Term::Triple(tt) => Some(triple_term_to_json(tt)),
                _ if !is_belief => policy.reifies_map.get(s_ref).cloned(),
                _ => None,
            };
            let delivery_cursor = reifier_cursors.get(s_ref).copied();

            if is_visibility_pred(p) {
                let tier = parse_visibility_tier(&q.o);
                if let Some(jt) = target_triple {
                    policy
                        .triple_tiers
                        .entry(jt)
                        .and_modify(|cur| *cur = (*cur).max(tier))
                        .or_insert(tier);
                } else if !is_belief {
                    policy
                        .subject_tiers
                        .entry(s_cow.into_owned())
                        .and_modify(|cur| *cur = (*cur).max(tier))
                        .or_insert(tier);
                }
            } else if is_visible_to_pred(p) {
                if let Some(actor) = named_or_blank_id(&q.o) {
                    if let Some(jt) = target_triple {
                        policy.restricted_triples.insert(jt.clone());
                        policy
                            .triple_deliveries
                            .entry((jt, actor))
                            .or_default()
                            .record(delivery_cursor);
                    } else if !is_belief {
                        policy
                            .subject_visible_to
                            .entry(s_cow.into_owned())
                            .or_default()
                            .insert(actor);
                    }
                }
            } else if is_cannot_observe_pred(p) {
                if let Some(jt) = target_triple {
                    if let Some(actor) = named_or_blank_id(&q.o) {
                        policy
                            .triple_cannot_observe
                            .entry(jt)
                            .or_default()
                            .insert(actor);
                    }
                } else if let Term::Triple(tt) = &q.o {
                    policy
                        .triple_cannot_observe
                        .entry(triple_term_to_json(tt))
                        .or_default()
                        .insert(s_cow.into_owned());
                } else if let Some(o_id) = named_or_blank_id(&q.o) {
                    if !is_belief {
                        let s_owned = s_cow.into_owned();
                        policy
                            .subject_cannot_observe
                            .entry(s_owned.clone())
                            .or_default()
                            .insert(o_id.clone());
                        policy
                            .subject_cannot_observe
                            .entry(o_id)
                            .or_default()
                            .insert(s_owned);
                    }
                }
            }
        }

        policy
    }

    #[inline]
    pub(crate) fn reifies_map(&self) -> &HashMap<String, JsonTripleTerm> {
        &self.reifies_map
    }

    #[inline]
    pub(crate) fn is_subject_denied(&self, subj: &str, perspective_iri: &str) -> bool {
        !self.subject_cannot_observe.is_empty()
            && self
                .subject_cannot_observe
                .get(subj)
                .is_some_and(|s| s.contains(perspective_iri))
    }

    #[inline]
    pub(crate) fn is_subject_private_for(&self, subj: &str, perspective_iri: &str) -> bool {
        if subj == perspective_iri {
            return false;
        }
        if self.subject_cannot_observe.is_empty()
            && self.subject_visible_to.is_empty()
            && self.subject_tiers.is_empty()
        {
            return false;
        }
        if self.is_subject_denied(subj, perspective_iri) {
            return true;
        }
        let explicit_grant = !self.subject_visible_to.is_empty()
            && self
                .subject_visible_to
                .get(subj)
                .is_some_and(|s| s.contains(perspective_iri));
        match self.subject_tiers.get(subj) {
            Some(&VisibilityTier::Private) => !explicit_grant,
            None if !self.subject_visible_to.is_empty()
                && self.subject_visible_to.contains_key(subj) =>
            {
                !explicit_grant
            }
            _ => false,
        }
    }

    #[inline]
    pub(crate) fn has_triple_level_policy(&self) -> bool {
        !self.triple_deliveries.is_empty()
            || !self.triple_tiers.is_empty()
            || !self.restricted_triples.is_empty()
            || !self.triple_cannot_observe.is_empty()
    }

    #[inline]
    fn has_any_node_hiding(&self, ctx: &VisibilityCtx<'_>) -> bool {
        !self.subject_cannot_observe.is_empty()
            || !self.subject_tiers.is_empty()
            || !self.subject_visible_to.is_empty()
            || !ctx.belief_nodes.is_empty()
            || !self.hidden_meta_reifiers.is_empty()
            || !self.hidden_director_nodes.is_empty()
    }

    pub(crate) fn is_quad_visible_opt<'a>(
        &'a self,
        q: &Quad,
        s_str: &str,
        jt: Option<&JsonTripleTerm>,
        ctx: &VisibilityCtx<'_>,
        reifier_cache: Option<&mut HashMap<&'a str, bool>>,
    ) -> Option<bool> {
        if is_cognition_meta_pred(q.p.0.as_str()) {
            return Some(false);
        }
        let in_belief = !ctx.belief_nodes.is_empty() && ctx.belief_nodes.contains(s_str);
        let is_own_belief = in_belief
            && ctx.belief_holder.get(s_str).map(String::as_str) == Some(ctx.perspective_iri);
        if ((in_belief
            || (!self.hidden_meta_reifiers.is_empty()
                && self.hidden_meta_reifiers.contains(s_str)))
            && !is_own_belief)
            || (!self.hidden_director_nodes.is_empty()
                && self.hidden_director_nodes.contains(s_str))
            || self.is_subject_denied(s_str, ctx.perspective_iri)
        {
            return Some(false);
        }
        if let Some(jt) = jt {
            if !self.triple_cannot_observe.is_empty()
                && self
                    .triple_cannot_observe
                    .get(jt)
                    .is_some_and(|s| s.contains(ctx.perspective_iri))
            {
                return Some(false);
            }
        } else if !self.triple_cannot_observe.is_empty() {
            return None;
        }
        if !is_own_belief {
            if !self.reifies_map.is_empty() {
                if let Some((rk, target)) = self.reifies_map.get_key_value(s_str) {
                    let vis = match reifier_cache {
                        Some(cache) => match cache.get(rk.as_str()).copied() {
                            Some(v) => v,
                            None => {
                                let v = self.is_triple_term_visible(target, ctx, 0);
                                cache.insert(rk.as_str(), v);
                                v
                            }
                        },
                        None => self.is_triple_term_visible(target, ctx, 0),
                    };
                    if !vis {
                        return Some(false);
                    }
                }
            }
            if matches!(&q.s, Term::Triple(tt) if !self.is_triple_term_visible(&triple_term_to_json(tt), ctx, 0))
                || self.term_references_hidden_node(&q.o, ctx, 0)
            {
                return Some(false);
            }
        }
        if s_str == ctx.perspective_iri || is_own_belief {
            return Some(true);
        }
        match jt {
            Some(jt) => Some(self.is_triple_delivery_or_scope(jt, Some(s_str), ctx)),
            None if !self.has_triple_level_policy() => {
                Some(self.is_subject_delivery_or_scope(s_str, ctx))
            }
            None => None,
        }
    }

    fn is_triple_term_visible(
        &self,
        jt: &JsonTripleTerm,
        ctx: &VisibilityCtx<'_>,
        depth: usize,
    ) -> bool {
        if depth > MAX_TERM_NEST_DEPTH
            || is_cognition_meta_pred(&jt.p)
            || is_world_retracted(ctx.world_truths.get(jt))
        {
            return false;
        }
        let s_id = json_term_id(&jt.s);
        if let Some(ref sid) = s_id {
            if self.is_subject_denied(sid, ctx.perspective_iri)
                || self.is_foreign_belief_or_meta(sid, ctx)
            {
                return false;
            }
        }
        if !self.triple_cannot_observe.is_empty()
            && self
                .triple_cannot_observe
                .get(jt)
                .is_some_and(|s| s.contains(ctx.perspective_iri))
        {
            return false;
        }
        if let JsonTerm::Triple {
            triple_term: inner_s,
        } = &jt.s
        {
            if !self.is_triple_term_visible(inner_s, ctx, depth + 1) {
                return false;
            }
        }
        if self.json_term_references_hidden(&jt.o, ctx, depth + 1) {
            return false;
        }
        if s_id.as_deref() == Some(ctx.perspective_iri) {
            return true;
        }
        self.is_triple_delivery_or_scope(jt, s_id.as_deref(), ctx)
    }

    fn is_triple_delivery_or_scope(
        &self,
        jt: &JsonTripleTerm,
        subj_id: Option<&str>,
        ctx: &VisibilityCtx<'_>,
    ) -> bool {
        let explicit_triple_delivered = !self.triple_deliveries.is_empty()
            && self
                .triple_deliveries
                .get(&(jt.clone(), ctx.perspective_iri.to_string()))
                .is_some_and(|g| g.is_active_at(ctx.query_cursor));
        if !self.triple_tiers.is_empty() {
            if let Some(&t_tier) = self.triple_tiers.get(jt) {
                return match t_tier {
                    VisibilityTier::Public => true,
                    VisibilityTier::Exposed => {
                        explicit_triple_delivered
                            || subj_id.is_some_and(|id| ctx.exposed_peers.contains(id))
                    }
                    VisibilityTier::Private => explicit_triple_delivered,
                };
            }
        }
        if (!self.restricted_triples.is_empty() && self.restricted_triples.contains(jt))
            || explicit_triple_delivered
        {
            return explicit_triple_delivered;
        }
        match subj_id {
            Some(s_str) => self.is_subject_delivery_or_scope(s_str, ctx),
            None => true,
        }
    }

    #[inline]
    fn is_subject_delivery_or_scope(&self, s_str: &str, ctx: &VisibilityCtx<'_>) -> bool {
        let explicit_subject_grant = !self.subject_visible_to.is_empty()
            && self
                .subject_visible_to
                .get(s_str)
                .is_some_and(|s| s.contains(ctx.perspective_iri));
        match self.subject_tiers.get(s_str).copied() {
            Some(VisibilityTier::Public) => true,
            Some(VisibilityTier::Exposed) => {
                explicit_subject_grant || ctx.exposed_peers.contains(s_str)
            }
            Some(VisibilityTier::Private) => explicit_subject_grant,
            None if !self.subject_visible_to.is_empty()
                && self.subject_visible_to.contains_key(s_str) =>
            {
                explicit_subject_grant
            }
            None => ctx.exposed_peers.contains(s_str) || !ctx.localized_subjects.contains(s_str),
        }
    }

    pub(crate) fn delivered_triples_for(
        &self,
        perspective_iri: &str,
        query_cursor: Option<u64>,
        world_truths: &HashMap<JsonTripleTerm, Truth4>,
    ) -> Vec<JsonTripleTerm> {
        let mut out = Vec::new();
        for ((jt, actor), grant) in &self.triple_deliveries {
            if actor != perspective_iri || !grant.is_active_at(query_cursor) {
                continue;
            }
            if !self.triple_cannot_observe.is_empty()
                && self
                    .triple_cannot_observe
                    .get(jt)
                    .is_some_and(|s| s.contains(perspective_iri))
            {
                continue;
            }
            if self.json_term_denied(&jt.s, perspective_iri, 0)
                || self.json_term_denied(&jt.o, perspective_iri, 0)
            {
                continue;
            }
            if is_world_retracted(world_truths.get(jt)) {
                continue;
            }
            out.push(jt.clone());
        }
        out
    }

    #[inline]
    fn term_references_hidden_node(&self, t: &Term, ctx: &VisibilityCtx<'_>, depth: usize) -> bool {
        if depth > MAX_TERM_NEST_DEPTH {
            return true;
        }
        match t {
            Term::Literal(_) => false,
            Term::NamedNode(n) => self.has_any_node_hiding(ctx) && self.is_id_hidden(&n.0, ctx),
            Term::BlankNode(b) => {
                self.has_any_node_hiding(ctx) && self.is_id_hidden(&format!("_:{b}"), ctx)
            }
            Term::Triple(tt) => {
                !self.is_triple_term_visible(&triple_term_to_json(tt), ctx, depth + 1)
            }
        }
    }

    fn json_term_references_hidden(
        &self,
        t: &JsonTerm,
        ctx: &VisibilityCtx<'_>,
        depth: usize,
    ) -> bool {
        if depth > MAX_TERM_NEST_DEPTH {
            return true;
        }
        match t {
            JsonTerm::Literal { .. } => false,
            JsonTerm::Iri { value } => {
                self.has_any_node_hiding(ctx) && self.is_id_hidden(value, ctx)
            }
            JsonTerm::Bnode { id } => {
                self.has_any_node_hiding(ctx) && self.is_id_hidden(&format!("_:{id}"), ctx)
            }
            JsonTerm::Triple { triple_term } => {
                !self.is_triple_term_visible(triple_term, ctx, depth + 1)
            }
        }
    }

    fn json_term_denied(&self, t: &JsonTerm, perspective_iri: &str, depth: usize) -> bool {
        if depth > MAX_TERM_NEST_DEPTH {
            return true;
        }
        match t {
            JsonTerm::Iri { value } => self.is_subject_denied(value, perspective_iri),
            JsonTerm::Bnode { id } => self.is_subject_denied(&format!("_:{id}"), perspective_iri),
            JsonTerm::Literal { .. } => false,
            JsonTerm::Triple { triple_term } => {
                (!self.triple_cannot_observe.is_empty()
                    && self
                        .triple_cannot_observe
                        .get(triple_term.as_ref())
                        .is_some_and(|s| s.contains(perspective_iri)))
                    || self.json_term_denied(&triple_term.s, perspective_iri, depth + 1)
                    || self.json_term_denied(&triple_term.o, perspective_iri, depth + 1)
            }
        }
    }

    #[inline]
    fn is_foreign_belief_or_meta(&self, id: &str, ctx: &VisibilityCtx<'_>) -> bool {
        if !ctx.belief_nodes.is_empty()
            && ctx.belief_nodes.contains(id)
            && ctx.belief_holder.get(id).map(String::as_str) != Some(ctx.perspective_iri)
        {
            return true;
        }
        (!self.hidden_meta_reifiers.is_empty() && self.hidden_meta_reifiers.contains(id))
            || (!self.hidden_director_nodes.is_empty() && self.hidden_director_nodes.contains(id))
    }

    pub(crate) fn is_canonical_fact_quad(
        &self,
        q: &Quad,
        s_str: &str,
        belief_nodes: &HashSet<String>,
    ) -> bool {
        if matches!(q.s, Term::Triple(_)) || is_cognition_meta_pred(&q.p.0) || is_sys_quad(q) {
            return false;
        }
        !(belief_nodes.contains(s_str)
            || (!self.hidden_meta_reifiers.is_empty() && self.hidden_meta_reifiers.contains(s_str))
            || (!self.hidden_director_nodes.is_empty()
                && self.hidden_director_nodes.contains(s_str))
            || self.reifies_map.contains_key(s_str))
    }

    #[inline]
    fn is_id_hidden(&self, id: &str, ctx: &VisibilityCtx<'_>) -> bool {
        self.is_subject_private_for(id, ctx.perspective_iri)
            || self.is_foreign_belief_or_meta(id, ctx)
    }
}

/// 将受限视角的可见命题与主体显式信念统一物化为供 `OP2`/`OP5` 求值的有效四元组切片。
pub fn materialize_scoped_effective_quads(
    all_quads: &[Quad],
    proj: &LoEpistemicProjection,
) -> Vec<Quad> {
    let vis_set: HashSet<&JsonTripleTerm> = proj.visible_triples.iter().collect();
    let negated: HashSet<&JsonTripleTerm> = proj
        .belief_truths
        .iter()
        .filter(|(_, tv)| matches!(**tv, Truth4::False | Truth4::Conflict))
        .map(|(jt, _)| jt)
        .collect();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for q in all_quads {
        let jt = JsonTripleTerm {
            s: JsonTerm::from_rdf_term(&q.s),
            p: q.p.0.clone(),
            o: JsonTerm::from_rdf_term(&q.o),
        };
        if vis_set.contains(&jt) && !negated.contains(&jt) {
            seen.insert(jt);
            out.push(q.clone());
        }
    }
    for jt in &proj.visible_triples {
        if !negated.contains(jt) && seen.insert(jt.clone()) {
            if let (Ok(s), Ok(o)) = (jt.s.to_rdf_term(), jt.o.to_rdf_term()) {
                out.push(Quad::triple(s, NamedNode::new(jt.p.clone()), o));
            }
        }
    }
    for (jt, &tv) in &proj.belief_truths {
        if tv == Truth4::True && seen.insert(jt.clone()) {
            if let (Ok(s), Ok(o)) = (jt.s.to_rdf_term(), jt.o.to_rdf_term()) {
                out.push(Quad::triple(s, NamedNode::new(jt.p.clone()), o));
            }
        }
    }
    out
}
