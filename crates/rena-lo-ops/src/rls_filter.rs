//! 纯 RDF Mandatory Marking / RLS 单快照过滤器与 Reifier 自隐藏计算（零 `rena-storage` 依赖）。

use crate::marking_compiler::canonical_triple_key;
use crate::ripple_helpers::sha256_hex;
use rena_lo_spi::rls::{CompiledBitMask, CompiledMarkingPolicyData};
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

pub const RDF_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";
const LO_SYS_GRAPH_PREFIX: &str = "urn:rena:lo:";

fn compute_rls_fingerprint(
    enabled: bool,
    gen: u64,
    is_admin: bool,
    allow: &BTreeSet<String>,
    deny: &BTreeSet<String>,
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(64);
    buf.push(u8::from(enabled));
    buf.extend_from_slice(&gen.to_le_bytes());
    buf.push(u8::from(is_admin));
    buf.extend_from_slice(&(allow.len() as u64).to_le_bytes());
    for a in allow {
        buf.extend_from_slice(&(a.len() as u64).to_le_bytes());
        buf.extend_from_slice(a.as_bytes());
    }
    buf.extend_from_slice(&(deny.len() as u64).to_le_bytes());
    for d in deny {
        buf.extend_from_slice(&(d.len() as u64).to_le_bytes());
        buf.extend_from_slice(d.as_bytes());
    }
    let hex = sha256_hex(&buf);
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0);
    }
    out
}

/// 已针对 `(CompiledMarkingPolicyData, caller, snapshot_reifiers)` 预求值的只读过滤器。
#[derive(Debug, Clone)]
pub struct CompiledLoSnapshotFilter {
    policy: Arc<CompiledMarkingPolicyData>,
    is_system_admin: bool,
    caller_allow: CompiledBitMask,
    caller_deny: CompiledBitMask,
    hidden_reifiers: HashSet<Term>,
    /// 策略中是否存在影响默认图/普通具名图内部四元组的细粒度规则或隐藏 Reifier。
    has_inner_restrictions: bool,
    /// 确定性指纹（绑定策略启用态、世代、主体等级与 allow/deny 集合），用于隔离读缓存。
    pub rls_fingerprint: [u8; 32],
}

impl CompiledLoSnapshotFilter {
    pub fn new(
        policy: Arc<CompiledMarkingPolicyData>,
        is_system_admin: bool,
        allow_markings: &BTreeSet<String>,
        deny_markings: &BTreeSet<String>,
        reifier_edges: &[(Option<String>, Quad)],
    ) -> Self {
        let rls_fingerprint = compute_rls_fingerprint(
            policy.marking_policy_enabled,
            policy.markings_generation,
            is_system_admin,
            allow_markings,
            deny_markings,
        );
        if !policy.marking_policy_enabled {
            return Self {
                policy,
                is_system_admin,
                caller_allow: CompiledBitMask::default(),
                caller_deny: CompiledBitMask::default(),
                hidden_reifiers: HashSet::new(),
                has_inner_restrictions: false,
                rls_fingerprint,
            };
        }
        let (caller_allow, caller_deny) = policy.encode_caller_masks(allow_markings, deny_markings);
        let has_inner_restrictions_base =
            policy.has_fine_grained_rules() || !policy.default_requirement.is_empty();
        let mut this = Self {
            policy,
            is_system_admin,
            caller_allow,
            caller_deny,
            hidden_reifiers: HashSet::new(),
            has_inner_restrictions: has_inner_restrictions_base,
            rls_fingerprint,
        };
        // 预计算不可见 Reifier（含显式 reifier_reqs、不可见命名图中的 reifies 边与嵌套传播）。
        if !this.policy.reifier_reqs.is_empty() || !reifier_edges.is_empty() {
            for (reif_iri, req) in &this.policy.reifier_reqs {
                if !req.permits(is_system_admin, &this.caller_allow, &this.caller_deny) {
                    this.hidden_reifiers
                        .insert(Term::NamedNode(NamedNode::new(reif_iri)));
                }
            }
            for _ in 0..4 {
                let mut changed = false;
                for (g_opt, q) in reifier_edges {
                    if q.p.0 != RDF_REIFIES || this.hidden_reifiers.contains(&q.s) {
                        continue;
                    }
                    let hidden_graph = g_opt
                        .as_deref()
                        .is_some_and(|g| !this.is_graph_visible_raw(Some(g)));
                    let hidden = hidden_graph
                        || match &q.o {
                            Term::Triple(tt) => !this.is_triple_term_visible(g_opt.as_deref(), tt),
                            _ => !this.is_quad_visible_inner(g_opt.as_deref(), q),
                        };
                    if hidden && this.hidden_reifiers.insert(q.s.clone()) {
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        if !this.hidden_reifiers.is_empty() {
            this.has_inner_restrictions = true;
        }
        this
    }

    #[inline]
    pub fn policy(&self) -> &Arc<CompiledMarkingPolicyData> {
        &self.policy
    }

    /// 命名图级准入判定（普通 SPARQL/GSP 一律隐藏所有 `urn:rena:lo:*` 系统图）。
    pub fn is_graph_visible(&self, graph_iri: Option<&str>) -> bool {
        if let Some(g) = graph_iri {
            if g.starts_with(LO_SYS_GRAPH_PREFIX) {
                return false;
            }
        }
        self.is_graph_visible_raw(graph_iri)
    }

    /// 内部图准入判定（供已解析 `LoRef` 分支或系统图控制面使用）。
    pub fn is_graph_visible_raw(&self, graph_iri: Option<&str>) -> bool {
        if !self.policy.marking_policy_enabled {
            return true;
        }
        let mut req = self.policy.default_requirement.clone();
        if let Some(g) = graph_iri {
            if let Some(gr) = self.policy.named_graph_reqs.get(g) {
                req.merge_from(gr);
            }
        }
        req.permits(self.is_system_admin, &self.caller_allow, &self.caller_deny)
    }

    /// `LoRef::Branch` 分支级可见性判定（供 `/lo/refs*` 实施 Oracle-Free 404）。
    pub fn is_branch_visible(&self, branch_name: &str) -> bool {
        if !self.policy.marking_policy_enabled {
            return true;
        }
        let mut req = self.policy.default_requirement.clone();
        if let Some(br) = self.policy.branch_reqs.get(branch_name) {
            req.merge_from(br);
        }
        let branch_g = rena_lo_spi::lo_branch_graph_iri(branch_name);
        if let Some(gr) = self.policy.named_graph_reqs.get(&branch_g) {
            req.merge_from(gr);
        }
        req.permits(self.is_system_admin, &self.caller_allow, &self.caller_deny)
    }

    /// 图是否无细粒度约束且整图可见（为 `true` 时可免逐条扫描过滤）。
    /// 启用策略时默认图恒走逐条过滤以剥离 `urn:rena:sys:delay:*` 内部连续状态；部门具名图保留 O(1) 快路径。
    pub fn is_graph_uniformly_visible(&self, graph_iri: Option<&str>) -> bool {
        if graph_iri.is_none() && self.policy.marking_policy_enabled {
            return false;
        }
        self.is_graph_visible(graph_iri) && !self.has_inner_restrictions
    }

    /// 单条四元组可见性判定（含 Reifier 自隐藏与递归 `TripleTerm` 检查）。
    pub fn is_quad_visible(&self, graph_iri: Option<&str>, quad: &Quad) -> bool {
        if !self.is_graph_visible(graph_iri) {
            return false;
        }
        self.is_quad_visible_inner(graph_iri, quad)
    }

    /// 供已合并 `LoRef` 快照使用的四元组判定（含图级准入、行/实体/谓词/Reifier）。
    pub fn is_merged_quad_visible(&self, quad: &Quad) -> bool {
        if !self.policy.marking_policy_enabled {
            return true;
        }
        let g_opt = quad.g.as_ref().map(|n| n.0.as_str());
        if !self.is_graph_visible_raw(g_opt) {
            return false;
        }
        self.is_quad_visible_inner(g_opt, quad)
    }

    fn is_quad_visible_inner(&self, graph_iri: Option<&str>, quad: &Quad) -> bool {
        if !self.policy.marking_policy_enabled {
            return true;
        }
        if quad.p.0 == "urn:rena:sys:delay:level"
            || matches!(&quad.s, Term::NamedNode(sn) if sn.0.starts_with("urn:rena:sys:delay:"))
        {
            return false;
        }
        if self.hidden_reifiers.contains(&quad.s) || self.hidden_reifiers.contains(&quad.o) {
            return false;
        }
        if !self.term_visible(graph_iri, &quad.s) || !self.term_visible(graph_iri, &quad.o) {
            return false;
        }
        let mut req = self.policy.default_requirement.clone();
        if let Some(g) = graph_iri {
            if let Some(gr) = self.policy.named_graph_reqs.get(g) {
                req.merge_from(gr);
            }
        }
        if let Term::NamedNode(ref sn) = quad.s {
            if let Some(er) = self.policy.entity_reqs.get(&sn.0) {
                req.merge_from(er);
            }
        }
        if let Some(pr) = self.policy.predicate_reqs.get(&quad.p.0) {
            req.merge_from(pr);
        }
        if let Term::NamedNode(ref on) = quad.o {
            if let Some(er) = self.policy.entity_reqs.get(&on.0) {
                req.merge_from(er);
            }
        }
        if !self.policy.triple_reqs.is_empty() {
            let tkey = canonical_triple_key(&quad.s, &quad.p, &quad.o);
            if let Some(tr) = self.policy.triple_reqs.get(&tkey) {
                req.merge_from(tr);
            }
        }
        req.permits(self.is_system_admin, &self.caller_allow, &self.caller_deny)
    }

    fn term_visible(&self, graph_iri: Option<&str>, term: &Term) -> bool {
        match term {
            Term::Triple(tt) => self.is_triple_term_visible(graph_iri, tt),
            other => !self.hidden_reifiers.contains(other),
        }
    }

    fn is_triple_term_visible(
        &self,
        graph_iri: Option<&str>,
        tt: &rena_rdf::triple_term::TripleTerm,
    ) -> bool {
        let synthetic = Quad::triple(tt.s().clone(), tt.p.clone(), tt.o().clone());
        self.is_quad_visible_inner(graph_iri, &synthetic)
    }
}

/// 包装共享基快照的 Layer 1 Mandatory RLS 只读视图（20 并发主体共享单份基快照）。
pub struct RlsFilteredLoSnapshotView {
    base: Arc<dyn rena_lo_spi::LoSnapshotView>,
    filter: Arc<CompiledLoSnapshotFilter>,
    filtered_graph_gens: std::collections::BTreeMap<String, u64>,
}

impl RlsFilteredLoSnapshotView {
    pub fn new(
        base: Arc<dyn rena_lo_spi::LoSnapshotView>,
        filter: Arc<CompiledLoSnapshotFilter>,
    ) -> Self {
        let filtered_graph_gens = base
            .graph_generations()
            .iter()
            .filter(|(k, _)| {
                k.strip_prefix("branch:")
                    .is_none_or(|b| filter.is_branch_visible(b))
            })
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        Self {
            base,
            filter,
            filtered_graph_gens,
        }
    }
}

impl rena_lo_spi::LoSnapshotView for RlsFilteredLoSnapshotView {
    fn dataset_name(&self) -> &str {
        self.base.dataset_name()
    }
    fn resolved_ref(&self) -> &rena_lo_spi::LoRef {
        self.base.resolved_ref()
    }
    fn dataset_incarnation(&self) -> usize {
        self.base.dataset_incarnation()
    }
    fn dataset_generation(&self) -> u64 {
        self.base.dataset_generation()
    }
    fn effective_state_generation(&self) -> u64 {
        self.base.effective_state_generation()
    }
    fn graph_generations(&self) -> &std::collections::BTreeMap<String, u64> {
        &self.filtered_graph_gens
    }
    fn authority_mode(&self) -> rena_lo_spi::AuthorityMode {
        self.base.authority_mode()
    }
    fn cursor(&self) -> u64 {
        self.base.cursor()
    }
    fn active_epoch(&self) -> u64 {
        self.base.active_epoch()
    }
    fn visit_merged_quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
        include_open_facts: bool,
        visitor: &mut dyn FnMut(&Quad) -> bool,
    ) {
        self.base
            .visit_merged_quads(s, p, o, include_open_facts, &mut |q| {
                if self.filter.is_merged_quad_visible(q) {
                    visitor(q)
                } else {
                    true
                }
            });
    }
    fn visit_open_facts(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        self.base.visit_open_facts(&mut |q| {
            if self.filter.is_merged_quad_visible(q) {
                visitor(q)
            } else {
                true
            }
        });
    }
    fn visit_open_slots(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        self.base.visit_open_slots(&mut |q| {
            if self.filter.is_merged_quad_visible(q) {
                visitor(q)
            } else {
                true
            }
        });
    }
    fn contains_triple(&self, s: &Term, p: &NamedNode, o: &Term, include_open_facts: bool) -> bool {
        self.filter
            .is_merged_quad_visible(&Quad::triple(s.clone(), p.clone(), o.clone()))
            && self.base.contains_triple(s, p, o, include_open_facts)
    }
}

pub fn parse_markings_expected_gen(
    body_exp: Option<u64>,
    cas: &rena_lo_spi::CasTarget,
) -> rena_lo_spi::LoResult<Option<u64>> {
    Ok(body_exp.or(cas.generation))
}

pub fn parse_markings_put_value(
    v: &serde_json::Value,
) -> rena_lo_spi::LoResult<rena_lo_spi::rls::MarkingsPutRequestDto> {
    serde_json::from_value(v.clone()).map_err(|e| {
        rena_lo_spi::lo_bad_req(
            "",
            "invalid_request_field",
            format!("invalid markings PUT body: {e}"),
            "MarkingsPutRequestDto",
        )
    })
}

pub fn parse_markings_patch_value(
    v: &serde_json::Value,
) -> rena_lo_spi::LoResult<rena_lo_spi::rls::MarkingsPatchRequestDto> {
    serde_json::from_value(v.clone()).map_err(|e| {
        rena_lo_spi::lo_bad_req(
            "",
            "invalid_request_field",
            format!("invalid markings PATCH body: {e}"),
            "MarkingsPatchRequestDto",
        )
    })
}

pub fn apply_markings_patch(
    cur: &CompiledMarkingPolicyData,
    req: &rena_lo_spi::rls::MarkingsPatchRequestDto,
) -> rena_lo_spi::LoResult<(
    bool,
    Option<String>,
    Vec<rena_lo_spi::rls::MarkingRuleDto>,
    u64,
)> {
    let mut by_key: std::collections::BTreeMap<String, rena_lo_spi::rls::MarkingRuleDto> = cur
        .rules
        .iter()
        .map(|r| (r.target.canonical_key(), r.clone()))
        .collect();
    for rem in &req.removals {
        by_key.remove(&rem.canonical_key());
    }
    for up in &req.upserts {
        by_key.insert(up.target.canonical_key(), up.clone());
    }
    let enabled = req
        .marking_policy_enabled
        .unwrap_or(cur.marking_policy_enabled);
    let default_req = req
        .default_required_marking
        .clone()
        .unwrap_or_else(|| cur.default_required_marking.clone());
    let rules: Vec<_> = by_key.into_values().collect();
    crate::marking_compiler::validate_marking_rules(default_req.as_deref(), &rules)?;
    Ok((enabled, default_req, rules, cur.markings_generation))
}

/// 稳定 FNV-1a 可见性等价类哈希（无命名图被隐藏时返回 `0`，供共享基快照分桶）。
pub fn vis_class_hash(filter: Option<&CompiledLoSnapshotFilter>) -> u64 {
    let Some(f) = filter.filter(|f| f.policy().marking_policy_enabled) else {
        return 0;
    };
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut any_hidden = !f.is_graph_visible_raw(None);
    let mut step = |b: u8| {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    step(u8::from(!any_hidden));
    for g in f.policy().named_graph_reqs.keys() {
        let vis = f.is_graph_visible_raw(Some(g));
        any_hidden |= !vis;
        step(u8::from(vis));
    }
    if any_hidden {
        h
    } else {
        0
    }
}

/// 包装任意 `RefResolverReadPort`，在进入 OP6 风洞前强制校验分支可见性并套用 Layer 1 RLS。
pub struct RlsRefResolver<'a> {
    pub inner: &'a dyn rena_lo_spi::RefResolverReadPort,
    pub filter: Option<Arc<CompiledLoSnapshotFilter>>,
}

impl rena_lo_spi::RefResolverReadPort for RlsRefResolver<'_> {
    fn resolve_read(
        &self,
        dataset_name: &str,
        target: &rena_lo_spi::LoRef,
        cursor: Option<u64>,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
    ) -> rena_lo_spi::LoResult<Arc<dyn rena_lo_spi::LoSnapshotView>> {
        if let (Some(f), rena_lo_spi::LoRef::Branch { name, .. }) = (&self.filter, target) {
            if !f.is_branch_visible(name) {
                return Err(rena_lo_spi::LoError::NotFound(format!(
                    "branch '{name}' not found"
                )));
            }
        }
        let base =
            self.inner
                .resolve_read(dataset_name, target, cursor, overlay_adds, overlay_deletes)?;
        Ok(match &self.filter {
            Some(f) => Arc::new(RlsFilteredLoSnapshotView::new(base, Arc::clone(f))),
            None => base,
        })
    }
}
