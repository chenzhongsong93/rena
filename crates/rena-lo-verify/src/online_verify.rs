//! 在线确定性核验适配层与 `/lo/ripple` 可选核验门禁（`#184` · `T-FINAL-08 / 09 / 10`）。
//!
//! 保持纯同步、零 LLM、零出网、零业务词硬编码；仅对既有 `E2` 确定性微内核做 Owned DTO 包装。

use crate::anti_self_licensing::{
    check_self_licensing_firewall, compute_backward_dependency_cone, ChangeSlot,
    DependencyGraphModel, FirewallDecision, ProposalMutation,
};
use crate::discrete_step::evaluate_discrete_transitions;
use crate::epistemic_receipt::EpistemicReceiptDto;
use crate::fiber_certifier::{
    certify_pointwise_fiber, FiberCertificationReport, FiberCertificationRequest,
};
use crate::l0_span_index::{L0SpanIndex, L0SpanRecord};
pub use crate::online_verify_types::{
    OnlineFiberCertInput, OnlineRippleAntiSelfLicensingSpec, OnlineRippleOpponentSpec,
    OnlineRipplePass2Spec, OnlineRippleVerificationSpec, OnlineVerifyRequest, OnlineVerifyResponse,
    PreparedRippleVerification, RippleCandidateVerificationReceipt,
};
use crate::opponent_witness::{verify_opponent_witness, FrozenChallengeHistorySet};
use crate::pass2_refutation::verify_refutation_frontier;
use crate::pass2_types::Pass2VerificationReceipt;
use crate::ripple_extract::{
    augment_proposal_from_quads, extract_dependency_graph_from_quads, merge_dependency_graphs,
};
use crate::verdict::{
    EpistemicVerdictStatus, ScopeCoverageCredential, UnlessCondition, VerifyError,
};
use rena_lo_spi::{RMETA_IN_RULE_SET, RMETA_PROLOGUE};
use rena_rdf::term::Quad;
use std::collections::BTreeSet;

fn merged_dependency_graph(
    base: &DependencyGraphModel,
    proposal: &ProposalMutation,
) -> DependencyGraphModel {
    let mut merged = base.clone();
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
    merged
}

fn run_fiber_cert(input: &OnlineFiberCertInput) -> Result<FiberCertificationReport, VerifyError> {
    certify_pointwise_fiber(&FiberCertificationRequest {
        family: &input.family,
        observer: &input.observer,
        observed_record: &input.observed_record,
        coverage: &input.coverage,
        depends_on_unverified_assumption: input.depends_on_unverified_assumption,
        candidate_injected_fields: &input.candidate_injected_fields,
        candidate_submitted_world_ids: input.candidate_submitted_world_ids.as_ref(),
        candidate_extra_worlds: &input.candidate_extra_worlds,
    })
}

fn build_span_index(spans: &[L0SpanRecord]) -> Result<L0SpanIndex, VerifyError> {
    let mut index = L0SpanIndex::new();
    for span in spans {
        index.ingest_span(span.clone())?;
    }
    Ok(index)
}

fn validate_frozen_set_non_empty(set: &FrozenChallengeHistorySet) -> Result<(), VerifyError> {
    if set.challenge_id.trim().is_empty()
        || set.agent_id.trim().is_empty()
        || set.histories.is_empty()
    {
        return Err(VerifyError::InvalidInput {
            pointer: "frozen_set".into(),
            message: "challenge_id, agent_id, and histories must be non-empty".into(),
        });
    }
    Ok(())
}

fn tag_caller_supplied(verdict: &mut EpistemicVerdictStatus) {
    if let EpistemicVerdictStatus::ConditionallySupported { covered_scope, .. } = verdict {
        let tag = "scope_origin:caller_supplied";
        if !covered_scope.notes.iter().any(|n| n == tag) {
            covered_scope.notes.push(tag.to_string());
        }
    }
}

/// 在候选循环外预构建 `L0SpanIndex` 与纪元/快照依赖图上下文
pub fn prepare_ripple_verification(
    spec: &OnlineRippleVerificationSpec,
    epoch_quads: &[Quad],
) -> Result<PreparedRippleVerification, VerifyError> {
    prepare_ripple_verification_with_context(spec, epoch_quads, &[])
}

/// 在候选循环外预构建 `L0SpanIndex` 与纪元 + 正典基准快照依赖图上下文
pub fn prepare_ripple_verification_with_context(
    spec: &OnlineRippleVerificationSpec,
    epoch_quads: &[Quad],
    base_quads: &[Quad],
) -> Result<PreparedRippleVerification, VerifyError> {
    let merged_dependency_graph = match &spec.anti_self_licensing {
        Some(asl) => {
            let eq = extract_dependency_graph_from_quads(epoch_quads, &[]);
            let bq = extract_dependency_graph_from_quads(base_quads, epoch_quads);
            let ctx = merge_dependency_graphs(&eq, &bq);
            merge_dependency_graphs(&asl.dependency_graph, &ctx)
        }
        None => DependencyGraphModel::default(),
    };
    let epoch_prologues = epoch_quads
        .iter()
        .filter(|q| q.p.0 == RMETA_PROLOGUE || q.p.0 == RMETA_IN_RULE_SET)
        .cloned()
        .collect();
    let pass2_index = match &spec.pass2_refutation {
        Some(p2) if p2.pass2_enabled => Some(build_span_index(&p2.spans)?),
        _ => None,
    };
    Ok(PreparedRippleVerification {
        spec: spec.clone(),
        merged_dependency_graph,
        epoch_prologues,
        pass2_index,
    })
}

/// 纯同步执行在线 `POST /lo/verify` 核验分派
pub fn execute_online_verify(
    req: &OnlineVerifyRequest,
) -> Result<OnlineVerifyResponse, VerifyError> {
    execute_online_verify_with_context(req, &[], &[])
}

/// 纯同步执行在线 `POST /lo/verify` 核验分派（合入激活 Schema Epoch 与正典快照依赖图）
pub fn execute_online_verify_with_context(
    req: &OnlineVerifyRequest,
    epoch_quads: &[Quad],
    base_quads: &[Quad],
) -> Result<OnlineVerifyResponse, VerifyError> {
    match req {
        OnlineVerifyRequest::AntiSelfLicensing {
            proposal,
            protected,
            dependency_graph,
            fiber_certification,
        } => {
            let ctx_graph = merge_dependency_graphs(
                &extract_dependency_graph_from_quads(epoch_quads, &[]),
                &extract_dependency_graph_from_quads(base_quads, epoch_quads),
            );
            let base_dep = merge_dependency_graphs(dependency_graph, &ctx_graph);
            let merged = merged_dependency_graph(&base_dep, proposal);
            let backward_cone = compute_backward_dependency_cone(protected, &merged);
            let decision = check_self_licensing_firewall(proposal, protected, &base_dep);
            let mut fiber_report = match fiber_certification {
                Some(fc) => Some(run_fiber_cert(fc.as_ref())?),
                None => None,
            };
            if let Some(ref mut fr) = fiber_report {
                tag_caller_supplied(&mut fr.verdict);
            }
            let fiber_refuted = fiber_report.as_ref().is_some_and(|r| {
                matches!(
                    r.verdict,
                    EpistemicVerdictStatus::RefutedOrInconsistent { .. }
                )
            });
            let passed = matches!(decision, FirewallDecision::Admitted { .. }) && !fiber_refuted;
            Ok(OnlineVerifyResponse::AntiSelfLicensing {
                decision,
                backward_cone,
                fiber_report,
                passed,
            })
        }
        OnlineVerifyRequest::Pass2Refutation { spans, request } => {
            let index = build_span_index(spans)?;
            let mut receipt = verify_refutation_frontier(&index, request)?;
            tag_caller_supplied(&mut receipt.verdict);
            let passed = !matches!(
                receipt.verdict,
                EpistemicVerdictStatus::RefutedOrInconsistent { .. }
            );
            Ok(OnlineVerifyResponse::Pass2Refutation { receipt, passed })
        }
        OnlineVerifyRequest::DiscreteTransition { request } => {
            let report = evaluate_discrete_transitions(request)?;
            Ok(OnlineVerifyResponse::DiscreteTransition { report })
        }
        OnlineVerifyRequest::OpponentWitness {
            frozen_set,
            strategy,
            assumption_tags,
        } => {
            validate_frozen_set_non_empty(frozen_set)?;
            let report = verify_opponent_witness(frozen_set, strategy, assumption_tags.clone())?;
            let passed = report.accepted;
            Ok(OnlineVerifyResponse::OpponentWitness { report, passed })
        }
    }
}

fn default_ripple_proposal(
    candidate_id: &str,
    written_predicates: &BTreeSet<String>,
    cursor: u64,
) -> ProposalMutation {
    ProposalMutation {
        proposal_id: format!("ripple:{candidate_id}"),
        slot: ChangeSlot::DeltaFactAction,
        target_predicates_written: written_predicates.clone(),
        added_rules: Vec::new(),
        added_sub_properties: Vec::new(),
        added_property_chains: Vec::new(),
        added_same_as_aliases: Vec::new(),
        authorized_transition: false,
        preconditions_met: true,
        resource_deducted: true,
        effective_cursor: cursor,
        current_cursor: cursor,
        distinguishing_expectations: Vec::new(),
        competing_explanations: Vec::new(),
        pending_checks: Vec::new(),
    }
}

fn push_unique_unless(dest: &mut Vec<UnlessCondition>, src: &[UnlessCondition]) {
    let mut seen: BTreeSet<String> = dest.iter().map(|u| u.condition_id.clone()).collect();
    for u in src {
        if seen.insert(u.condition_id.clone()) {
            dest.push(u.clone());
        }
    }
}

fn build_dto_from_verdict(
    verdict: EpistemicVerdictStatus,
    factored_unless_count: usize,
    covered_scope: ScopeCoverageCredential,
) -> EpistemicReceiptDto {
    EpistemicReceiptDto {
        qualification_level: verdict.qualification_level(),
        universal_assertion: verdict.is_universal_assertion(),
        verdict,
        factored_unless_count,
        covered_scope,
    }
}

fn merge_ripple_epistemic_receipt(
    base_receipt: &EpistemicReceiptDto,
    fiber_report: Option<&FiberCertificationReport>,
    pass2_receipt: Option<&Pass2VerificationReceipt>,
    vetoed: bool,
    primary_veto_code: Option<String>,
    veto_reasons: &[String],
) -> EpistemicReceiptDto {
    let mut scope = base_receipt.covered_scope.clone();
    if vetoed {
        if matches!(
            base_receipt.verdict,
            EpistemicVerdictStatus::RefutedOrInconsistent { .. }
        ) {
            return base_receipt.clone();
        }
        scope.closure_complete = false;
        let reason_code = primary_veto_code.unwrap_or_else(|| "VERIFICATION_VETOED".into());
        return build_dto_from_verdict(
            EpistemicVerdictStatus::RefutedOrInconsistent {
                reason_code,
                details: veto_reasons.to_vec(),
            },
            0,
            scope,
        );
    }

    if matches!(
        base_receipt.verdict,
        EpistemicVerdictStatus::RefutedOrInconsistent { .. }
            | EpistemicVerdictStatus::TruncatedBudget { .. }
    ) {
        return base_receipt.clone();
    }
    if let Some(p2) = pass2_receipt {
        if matches!(p2.verdict, EpistemicVerdictStatus::TruncatedBudget { .. }) {
            scope.closure_complete = false;
            return build_dto_from_verdict(p2.verdict.clone(), 0, scope);
        }
    }
    if let Some(fr) = fiber_report {
        if matches!(
            fr.verdict,
            EpistemicVerdictStatus::UnidentifiedCompetingWorlds { .. }
        ) {
            scope.closure_complete = false;
            return build_dto_from_verdict(fr.verdict.clone(), 0, scope);
        }
    }
    if matches!(
        base_receipt.verdict,
        EpistemicVerdictStatus::UnknownUnobserved { .. }
    ) {
        return base_receipt.clone();
    }
    if let Some(fr) = fiber_report {
        if matches!(fr.verdict, EpistemicVerdictStatus::UnknownUnobserved { .. }) {
            scope.closure_complete = false;
            return build_dto_from_verdict(fr.verdict.clone(), 0, scope);
        }
    }

    let mut unless = Vec::new();
    let mut if_obs = Vec::new();
    let mut merge_notes = |notes: &[String]| {
        for n in notes {
            if !scope.notes.iter().any(|x| x == n) {
                scope.notes.push(n.clone());
            }
        }
    };
    if let EpistemicVerdictStatus::ConditionallySupported {
        unless_conditions,
        if_observed,
        covered_scope,
    } = &base_receipt.verdict
    {
        push_unique_unless(&mut unless, unless_conditions);
        if_obs.extend(if_observed.iter().cloned());
        merge_notes(&covered_scope.notes);
    }
    if let Some(fr) = fiber_report {
        if let EpistemicVerdictStatus::ConditionallySupported {
            unless_conditions,
            if_observed,
            covered_scope,
        } = &fr.verdict
        {
            scope.closure_complete &= covered_scope.closure_complete;
            push_unique_unless(&mut unless, unless_conditions);
            if_obs.extend(if_observed.iter().cloned());
            merge_notes(&covered_scope.notes);
        }
    }
    if let Some(p2) = pass2_receipt {
        if let EpistemicVerdictStatus::ConditionallySupported {
            unless_conditions,
            if_observed,
            covered_scope,
        } = &p2.verdict
        {
            scope.closure_complete &= covered_scope.closure_complete;
            push_unique_unless(&mut unless, unless_conditions);
            if_obs.extend(if_observed.iter().cloned());
            merge_notes(&covered_scope.notes);
        }
    }

    if unless.is_empty() && scope.closure_complete {
        base_receipt.clone()
    } else {
        scope.closure_complete = false;
        let cnt = unless.len();
        build_dto_from_verdict(
            EpistemicVerdictStatus::ConditionallySupported {
                unless_conditions: unless,
                if_observed: if_obs,
                covered_scope: scope.clone(),
            },
            cnt,
            scope,
        )
    }
}

/// 对 `/lo/ripple` 单候选执行预编译的在线确定性核验并合并诚实六态回执
pub fn evaluate_ripple_candidate_verification_prepared(
    candidate_id: &str,
    adds: &[Quad],
    deletes: &[Quad],
    cursor: u64,
    prepared: &PreparedRippleVerification,
    base_receipt: &EpistemicReceiptDto,
) -> Result<(RippleCandidateVerificationReceipt, EpistemicReceiptDto), VerifyError> {
    let written: BTreeSet<String> = adds
        .iter()
        .chain(deletes.iter())
        .map(|q| q.p.0.clone())
        .collect();
    eval_ripple_candidate_inner(
        candidate_id,
        &written,
        adds,
        deletes,
        &prepared.epoch_prologues,
        cursor,
        &prepared.spec,
        &prepared.merged_dependency_graph,
        prepared.pass2_index.as_ref(),
        base_receipt,
    )
}

/// 对 `/lo/ripple` 单候选执行可选在线确定性核验并合并诚实六态回执
pub fn evaluate_ripple_candidate_verification(
    candidate_id: &str,
    written_predicates: &BTreeSet<String>,
    cursor: u64,
    spec: &OnlineRippleVerificationSpec,
    base_receipt: &EpistemicReceiptDto,
) -> Result<(RippleCandidateVerificationReceipt, EpistemicReceiptDto), VerifyError> {
    let dep = spec
        .anti_self_licensing
        .as_ref()
        .map(|a| a.dependency_graph.clone())
        .unwrap_or_default();
    let idx = match &spec.pass2_refutation {
        Some(p2) if p2.pass2_enabled => Some(build_span_index(&p2.spans)?),
        _ => None,
    };
    eval_ripple_candidate_inner(
        candidate_id,
        written_predicates,
        &[],
        &[],
        &[],
        cursor,
        spec,
        &dep,
        idx.as_ref(),
        base_receipt,
    )
}

#[allow(clippy::too_many_arguments)]
fn eval_ripple_candidate_inner(
    candidate_id: &str,
    written_predicates: &BTreeSet<String>,
    adds: &[Quad],
    deletes: &[Quad],
    epoch_prologues: &[Quad],
    cursor: u64,
    spec: &OnlineRippleVerificationSpec,
    dep_graph: &DependencyGraphModel,
    pass2_index: Option<&L0SpanIndex>,
    base_receipt: &EpistemicReceiptDto,
) -> Result<(RippleCandidateVerificationReceipt, EpistemicReceiptDto), VerifyError> {
    let (mut vetoed, mut primary_veto_code, mut veto_reasons) = (false, None::<String>, Vec::new());
    let (mut firewall_dec, mut fiber_rep, mut pass2_enabled, mut pass2_rep, mut opponent_rep) =
        (None, None, None, None, None);

    if let Some(asl) = &spec.anti_self_licensing {
        let proposal = asl
            .candidate_proposals
            .get(candidate_id)
            .cloned()
            .unwrap_or_else(|| {
                augment_proposal_from_quads(
                    default_ripple_proposal(candidate_id, written_predicates, cursor),
                    adds,
                    deletes,
                    epoch_prologues,
                )
            });
        let dec = check_self_licensing_firewall(&proposal, &asl.protected, dep_graph);
        if let FirewallDecision::Rejected {
            reason_code,
            violated_predicates,
            ..
        } = &dec
        {
            vetoed = true;
            primary_veto_code.get_or_insert_with(|| reason_code.clone());
            veto_reasons.push(format!("{reason_code}: {:?}", violated_predicates));
        }
        firewall_dec = Some(dec);

        if let Some(fc) = asl.candidate_fiber_certifications.get(candidate_id) {
            let mut fr = run_fiber_cert(fc)?;
            tag_caller_supplied(&mut fr.verdict);
            if let EpistemicVerdictStatus::RefutedOrInconsistent {
                reason_code,
                details,
            } = &fr.verdict
            {
                vetoed = true;
                primary_veto_code.get_or_insert_with(|| reason_code.clone());
                veto_reasons.extend(details.iter().cloned());
            }
            fiber_rep = Some(fr);
        }
    }

    if let Some(p2) = &spec.pass2_refutation {
        pass2_enabled = Some(p2.pass2_enabled);
        if p2.pass2_enabled {
            if let Some(req) = p2
                .per_candidate_requests
                .get(candidate_id)
                .or(p2.default_request.as_ref())
            {
                let mut rec = match pass2_index {
                    Some(idx) => verify_refutation_frontier(idx, req)?,
                    None => verify_refutation_frontier(&build_span_index(&p2.spans)?, req)?,
                };
                tag_caller_supplied(&mut rec.verdict);
                if let EpistemicVerdictStatus::RefutedOrInconsistent {
                    reason_code,
                    details,
                } = &rec.verdict
                {
                    vetoed = true;
                    primary_veto_code.get_or_insert_with(|| reason_code.clone());
                    veto_reasons.extend(details.iter().cloned());
                }
                pass2_rep = Some(rec);
            }
        }
    }

    if let Some(ow) = &spec.opponent_witness {
        if let Some(strat) = ow
            .per_candidate_strategies
            .get(candidate_id)
            .or(ow.default_strategy.as_ref())
        {
            validate_frozen_set_non_empty(&ow.frozen_set)?;
            let rep = verify_opponent_witness(&ow.frozen_set, strat, ow.assumption_tags.clone())?;
            if !rep.accepted {
                vetoed = true;
                primary_veto_code.get_or_insert_with(|| "OPPONENT_WITNESS_REJECTED".into());
                for v in &rep.violations {
                    veto_reasons.push(format!("{:?}: {}", v.code, v.detail));
                }
            }
            opponent_rep = Some(rep);
        }
    }

    let merged_receipt = merge_ripple_epistemic_receipt(
        base_receipt,
        fiber_rep.as_ref(),
        pass2_rep.as_ref(),
        vetoed,
        primary_veto_code,
        &veto_reasons,
    );
    let vr = RippleCandidateVerificationReceipt {
        anti_self_licensing: firewall_dec,
        fiber_report: fiber_rep,
        pass2_enabled,
        pass2_receipt: pass2_rep,
        opponent_report: opponent_rep,
        vetoed,
        veto_reasons,
    };
    Ok((vr, merged_receipt))
}
