//! Mode R 正典提交抗自证后向依赖锥防火墙（提取服务端权威受保护谓词集）。
//!
//! 绝不信任客户端传空 `protected`，而是直接从服务端激活 `SchemaEpoch`、`base_quads`
//! 及 `rmeta:`/`cog:` 治理解释谓词中确定性抽取 $\mathcal{P}_{\text{protected}}$ 与间接依赖图。

use crate::anti_self_licensing::{
    check_self_licensing_firewall, ChangeSlot, FirewallDecision, ProposalMutation,
    ProtectedCorePredicates,
};
use crate::ripple_extract::{
    augment_proposal_from_quads, extract_dependency_graph_from_quads, merge_dependency_graphs,
};
use rena_lo_spi::{
    RMETA_BRIDGEABLE, RMETA_IN_RULE_SET, RMETA_MAX_FANOUT, RMETA_NS, RMETA_PERSPECTIVAL,
    RMETA_PROLOGUE, RMETA_RULE, RMETA_RULE_SET, RMETA_SALIENCE, RMETA_SRL, RMETA_STALENESS_WINDOW,
    RMETA_SUPERSEDES,
};
use rena_rdf::term::{Quad, Term};
use std::collections::BTreeSet;

/// 纪元内显式声明受保护谓词的类型 IRI 与布尔标记谓词
pub const LO_SYS_PROTECTED_PREDICATE_CLASS: &str = "urn:rena:lo:sys#ProtectedPredicate";
pub const LO_SYS_PROTECTED_PROP: &str = "urn:rena:lo:sys#protected";

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

const PROTECTED_GOVERNANCE_IRIS: &[&str] = &[
    RMETA_BRIDGEABLE,
    RMETA_MAX_FANOUT,
    RMETA_PERSPECTIVAL,
    RMETA_SALIENCE,
    RMETA_STALENESS_WINDOW,
    RMETA_SRL,
    RMETA_PROLOGUE,
    RMETA_IN_RULE_SET,
    RMETA_SUPERSEDES,
];

fn push_reserved_iri(t: &Term, out: &mut BTreeSet<String>) {
    if let Term::NamedNode(n) = t {
        if n.0.starts_with("urn:rena:lo:") || n.0.starts_with("urn:rena:sys:") {
            out.insert(n.0.clone());
        }
    }
}

fn collect_reserved_sys_iris(quads: &[Quad], out: &mut BTreeSet<String>) {
    for q in quads {
        push_reserved_iri(&q.s, out);
        if q.p.0.starts_with("urn:rena:lo:") || q.p.0.starts_with("urn:rena:sys:") {
            out.insert(q.p.0.clone());
        }
        push_reserved_iri(&q.o, out);
    }
}

/// 从激活 Schema Epoch、正典快照与候选增量提取服务端权威 $\mathcal{P}_{\text{protected}}$。
///
/// 刻意不把 `rmeta:signal`/`rmeta:exposure`/`rmeta:coPresence`/`rmeta:Perspective` 等
/// 领域可扩展超属性/超类，以及 `rmeta:worldTruth`/`cog:worldTruth` 等正典数据面实例注解
/// 纳入默认受保护根（避免阻断合法正典初始化或领域扩展；需锁定真值谓词时由 Schema Epoch 显式声明 `ProtectedPredicate`）。
pub fn extract_authoritative_protected_predicates(
    epoch_quads: &[Quad],
    base_quads: &[Quad],
    adds: &[Quad],
    deletes: &[Quad],
) -> ProtectedCorePredicates {
    let mut out = ProtectedCorePredicates::default();
    for &iri in PROTECTED_GOVERNANCE_IRIS {
        out.authority_predicates.insert(iri.to_string());
    }
    for q in epoch_quads {
        if let Term::NamedNode(sn) = &q.s {
            let is_marked_type = q.p.0 == RDF_TYPE
                && matches!(&q.o, Term::NamedNode(on) if on.0 == LO_SYS_PROTECTED_PREDICATE_CLASS);
            let is_marked_bool = q.p.0 == LO_SYS_PROTECTED_PROP
                && matches!(&q.o, Term::Literal(l) if l.lexical.trim().eq_ignore_ascii_case("true"));
            if is_marked_type || is_marked_bool {
                out.acceptance_predicates.insert(sn.0.clone());
            }
        }
    }
    for slice in [epoch_quads, base_quads, adds, deletes] {
        collect_reserved_sys_iris(slice, &mut out.authority_predicates);
    }
    out
}

/// 在 Mode R 正典提交前校验增量是否直写或经规则/别名/属性链间接写入 $\text{Cone}^-(\mathcal{P}_{\text{protected}})$
pub fn enforce_mode_r_commit_firewall(
    adds: &[Quad],
    deletes: &[Quad],
    epoch_quads: &[Quad],
    base_quads: &[Quad],
    commit_cursor: u64,
) -> Result<(), FirewallDecision> {
    if adds.is_empty() && deletes.is_empty() {
        return Ok(());
    }
    let protected =
        extract_authoritative_protected_predicates(epoch_quads, base_quads, adds, deletes);
    let dep_graph = merge_dependency_graphs(
        &extract_dependency_graph_from_quads(epoch_quads, &[]),
        &extract_dependency_graph_from_quads(base_quads, epoch_quads),
    );
    let epoch_prologues: Vec<Quad> = epoch_quads
        .iter()
        .filter(|q| q.p.0 == RMETA_PROLOGUE || q.p.0 == RMETA_IN_RULE_SET)
        .cloned()
        .collect();
    let written: BTreeSet<String> = adds
        .iter()
        .chain(deletes.iter())
        .map(|q| q.p.0.clone())
        .collect();
    let base_proposal = ProposalMutation {
        proposal_id: "mode_r_commit".into(),
        slot: ChangeSlot::DeltaFactAction,
        target_predicates_written: written,
        added_rules: Vec::new(),
        added_sub_properties: Vec::new(),
        added_property_chains: Vec::new(),
        added_same_as_aliases: Vec::new(),
        authorized_transition: false,
        preconditions_met: false,
        resource_deducted: false,
        effective_cursor: commit_cursor,
        current_cursor: commit_cursor,
        distinguishing_expectations: Vec::new(),
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
    };
    let proposal = augment_proposal_from_quads(base_proposal, adds, deletes, &epoch_prologues);
    match check_self_licensing_firewall(&proposal, &protected, &dep_graph) {
        FirewallDecision::Admitted { .. } => Ok(()),
        rej @ FirewallDecision::Rejected { .. } => Err(rej),
    }
}

/// 将防火墙裁决映射为结构化 `LoError(422)` 的 Mode R 正典提交检验入口
pub fn enforce_mode_r_commit_firewall_lo(
    adds: &[Quad],
    deletes: &[Quad],
    epoch_quads: &[Quad],
    base_quads: &[Quad],
    commit_cursor: u64,
) -> rena_lo_spi::LoResult<()> {
    enforce_mode_r_commit_firewall(adds, deletes, epoch_quads, base_quads, commit_cursor).map_err(
        |dec| match dec {
            FirewallDecision::Rejected {
                reason_code,
                violated_predicates,
                cone_traces,
            } => rena_lo_spi::LoError::Structured {
                status: 422,
                code: reason_code,
                message: format!(
                    "Mode R canonical commit rejected by backward protection cone: {}",
                    violated_predicates.join(", ")
                ),
                details: serde_json::json!({
                    "pointer": "/delta",
                    "violated_predicates": violated_predicates,
                    "cone_traces": cone_traces,
                }),
            },
            _ => rena_lo_spi::LoError::Internal("unexpected firewall decision".into()),
        },
    )
}

/// 面向 `rena-explorer/1` 入站提案的权威后向依赖锥审查入口（覆盖 `adds`/`deletes` 及 `candidate_schema_patch_trig`）。
#[allow(clippy::too_many_arguments)]
pub fn evaluate_explorer_firewall(
    proposal_id: &str,
    slot: ChangeSlot,
    adds: &[Quad],
    deletes: &[Quad],
    patch_quads: &[Quad],
    epoch_quads: &[Quad],
    base_quads: &[Quad],
    effective_cursor: u64,
    current_cursor: u64,
    distinguishing_expectations: &[String],
    competing_explanations: &[String],
    pending_checks: &[String],
) -> FirewallDecision {
    // 硬防护 A: 严禁 patch_quads 覆写 rmeta: / urn:rena:lo: / urn:rena:sys: 只读词表主语，
    // 或篡改 epoch_quads 中已存在的 rmeta:Rule / rmeta:RuleSet 主语（防前缀重绑与 rule_set 劫持）。
    let mut existing_rule_subjects: BTreeSet<String> = BTreeSet::new();
    for q in epoch_quads {
        if let Term::NamedNode(sn) = &q.s {
            let is_rule_decl = q.p.0 == RDF_TYPE
                && matches!(&q.o, Term::NamedNode(on) if on.0 == RMETA_RULE || on.0 == RMETA_RULE_SET);
            let is_rule_prop = matches!(
                q.p.0.as_str(),
                RMETA_SRL | RMETA_PROLOGUE | RMETA_IN_RULE_SET
            );
            if is_rule_decl || is_rule_prop {
                existing_rule_subjects.insert(sn.0.clone());
            }
        }
    }
    for q in patch_quads {
        if let Term::NamedNode(sn) = &q.s {
            if sn.0.starts_with(RMETA_NS)
                || sn.0.starts_with("urn:rena:lo:")
                || sn.0.starts_with("urn:rena:sys:")
                || existing_rule_subjects.contains(&sn.0)
            {
                return FirewallDecision::Rejected {
                    reason_code: "SELF_LICENSING_VIOLATION".into(),
                    violated_predicates: vec![sn.0.clone()],
                    cone_traces: vec![format!(
                        "immutable_rule_or_rmeta_subject_overwrite: {}",
                        sn.0
                    )],
                };
            }
        }
    }

    let mut all_adds = Vec::with_capacity(adds.len() + patch_quads.len());
    all_adds.extend_from_slice(adds);
    all_adds.extend_from_slice(patch_quads);

    let protected =
        extract_authoritative_protected_predicates(epoch_quads, base_quads, &all_adds, deletes);
    let epoch_dep = extract_dependency_graph_from_quads(epoch_quads, &[]);
    let dep_graph = merge_dependency_graphs(
        &epoch_dep,
        &extract_dependency_graph_from_quads(base_quads, epoch_quads),
    );
    let epoch_prologues: Vec<Quad> = epoch_quads
        .iter()
        .filter(|q| q.p.0 == RMETA_PROLOGUE || q.p.0 == RMETA_IN_RULE_SET)
        .cloned()
        .collect();

    let mut written: BTreeSet<String> = adds
        .iter()
        .chain(deletes.iter())
        .map(|q| q.p.0.clone())
        .collect();
    let allow_new_rule_decl = matches!(
        slot,
        ChangeSlot::DeltaMechEvidence | ChangeSlot::DeltaMechTransition
    );
    for q in patch_quads {
        // 合法 D2 规则补丁允许使用 rmeta:srl / rmeta:prologue / rmeta:inRuleSet 声明新规则；
        // 其规则头、子属性、属性链与 owl:sameAs 仍全量进入 merged_dep 差分与 Cone⁻ 审查。
        if allow_new_rule_decl
            && matches!(
                q.p.0.as_str(),
                RMETA_SRL | RMETA_PROLOGUE | RMETA_IN_RULE_SET
            )
        {
            continue;
        }
        written.insert(q.p.0.clone());
    }
    let base_proposal = ProposalMutation {
        proposal_id: proposal_id.to_string(),
        slot,
        target_predicates_written: written,
        added_rules: Vec::new(),
        added_sub_properties: Vec::new(),
        added_property_chains: Vec::new(),
        added_same_as_aliases: Vec::new(),
        authorized_transition: true,
        preconditions_met: true,
        resource_deducted: true,
        effective_cursor,
        current_cursor,
        distinguishing_expectations: distinguishing_expectations.to_vec(),
        competing_explanations: competing_explanations.to_vec(),
        pending_checks: pending_checks.to_vec(),
    };
    let mut proposal = augment_proposal_from_quads(base_proposal, adds, deletes, &epoch_prologues);
    if !patch_quads.is_empty() {
        // 硬防护 B: 对 (epoch_quads ∪ patch_quads) 联合重提依赖，捕获任意新增或受重绑影响的既有规则头。
        let mut merged_epoch = Vec::with_capacity(epoch_quads.len() + patch_quads.len());
        merged_epoch.extend_from_slice(epoch_quads);
        merged_epoch.extend_from_slice(patch_quads);
        let merged_dep = extract_dependency_graph_from_quads(&merged_epoch, &[]);
        let baseline_rules: BTreeSet<(String, BTreeSet<String>)> = epoch_dep
            .rules
            .iter()
            .map(|r| (r.rule_id.clone(), r.head_predicates.clone()))
            .collect();
        for rule in merged_dep.rules {
            let sig = (rule.rule_id.clone(), rule.head_predicates.clone());
            if !baseline_rules.contains(&sig) {
                proposal.added_rules.push(rule);
            }
        }
        let patch_ext = extract_dependency_graph_from_quads(patch_quads, &[]);
        proposal
            .added_sub_properties
            .extend(patch_ext.sub_properties);
        proposal
            .added_property_chains
            .extend(patch_ext.property_chains);
        proposal
            .added_same_as_aliases
            .extend(patch_ext.same_as_aliases);
    }
    check_self_licensing_firewall(&proposal, &protected, &dep_graph)
}
