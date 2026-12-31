//! Living Ontology v2 `OP6` 风洞多假设试演引擎（`/lo/ripple`，Wave 2 + Wave 3.5C）。

use crate::awaken::LoAwakenService;
use crate::awaken_types::AwakenRequest;
use crate::{borrowed_or_collect, check_cancel};
use rena_lo_ops::{
    build_candidate_quads, compute_pareto_frontier, diff_facets, outcome_dim_score,
    parse_ripple_quads, redacted_hidden_violation, resolve_ablation, structural_fingerprint,
    violation_key, ViolationKey,
};
pub use rena_lo_ops::{
    RippleCandidateOutcomeDto, RippleRequest, RippleResponse, MAX_RIPPLE_CANDIDATES,
};
use rena_lo_spi::{
    lo_bad_req, validate_pareto_preferences, validate_user_delta_quads, LoError, LoQuotaPolicy,
    LoRef, LoResult, LoSnapshotView, OverlaySnapshotView, RefResolverReadPort, RippleClusterDto,
    RippleMetaDto, LO_SH_VIOLATION,
};
use rena_lo_verify::{
    derive_ripple_candidate_receipt, evaluate_ripple_candidate_verification_prepared,
    prepare_ripple_verification_with_context, PreparedRippleVerification,
};
use rena_rdf::term::Quad;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[allow(clippy::too_many_arguments)]
pub fn execute_ripple(
    resolver: &dyn RefResolverReadPort,
    awaken: &LoAwakenService,
    epoch_entry: Option<&crate::schema_epoch::CompiledEpochEntry>,
    dataset_name: &str,
    req: &RippleRequest,
    quota: &LoQuotaPolicy,
    caller_is_exempt: bool,
    cancel: Option<&AtomicBool>,
) -> LoResult<RippleResponse> {
    if req.candidates.is_empty() || req.candidates.len() > MAX_RIPPLE_CANDIDATES {
        return Err(lo_bad_req(
            "/candidates",
            "invalid_candidate_count",
            format!(
                "candidates {} not in 1..={MAX_RIPPLE_CANDIDATES}",
                req.candidates.len()
            ),
            "1..=8 candidates",
        ));
    }
    if let Some(prefs) = &req.preferences {
        validate_pareto_preferences(prefs)?;
    }

    let mut seen = BTreeSet::new();
    let mut parsed = Vec::with_capacity(req.candidates.len());
    for (i, c) in req.candidates.iter().enumerate() {
        let id = c.id.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            return Err(lo_bad_req(
                format!("/candidates/{i}/id"),
                "invalid_candidate_id",
                format!("duplicate/empty id '{}'", c.id),
                "unique non-empty id",
            ));
        }
        let adds = parse_ripple_quads(
            &c.adds,
            c.adds_rdf.as_deref(),
            &format!("/candidates/{i}/adds"),
        )?;
        let deletes = parse_ripple_quads(
            &c.deletes,
            c.deletes_rdf.as_deref(),
            &format!("/candidates/{i}/deletes"),
        )?;
        if adds.len() + deletes.len() > quota.max_delta_quads_per_request {
            return Err(LoError::PayloadTooLarge(format!(
                "candidate '{}' exceeds max {} quads",
                c.id, quota.max_delta_quads_per_request
            )));
        }
        validate_user_delta_quads(&adds, &deletes, &format!("/candidates/{i}"))?;
        parsed.push((id.to_string(), c.label.clone(), adds, deletes));
    }

    let base_ref = req
        .ref_target
        .clone()
        .unwrap_or(LoRef::Canonical { generations: None });
    let base_snap = resolver.resolve_read(dataset_name, &base_ref, Some(req.cursor), None, None)?;
    let base_req = AwakenRequest {
        focus: req.focus.clone(),
        target_anchors: req.target_anchors.clone(),
        perspectives: req.perspectives.clone(),
        cursor: req.cursor,
        ref_target: Some(base_snap.resolved_ref().clone()),
        facets: req.facets.clone(),
        rank_by: req.rank_by.clone(),
        budget: req.budget.clone(),
        include_open_facts: req.include_open_facts,
        ablate: req.ablate.clone(),
        caller_scope_actor: req.caller_scope_actor.clone(),
        factored_hypotheses: req.factored_hypotheses.clone(),
        staleness_weight: req.staleness_weight,
        staleness_window_cursors: req.staleness_window_cursors,
    };

    // Carbon A4：风洞绝不读/写 LoReadCache；预收集 base_quads 复用给基线与所有候选并禁止双层 OP5 抢核
    let ablation = resolve_ablation(base_req.ablate.as_ref());
    let include_open_facts = base_req.include_open_facts && !ablation.disable_open_facts_overlay;
    let mut base_buf = Vec::new();
    let base_quads = borrowed_or_collect(&*base_snap, include_open_facts, None, &mut base_buf);
    let allow_nested_op5_spawn = parsed.len() <= 1;

    let base_sem = awaken.awaken_snapshot_with_options(
        &*base_snap,
        epoch_entry,
        &base_req,
        caller_is_exempt,
        cancel,
        true,
        Some(base_quads),
        true,
    )?;
    let base_resp = &base_sem.response;
    let (base_sigs, base_facets) = (&base_sem.full_signal_keys, &base_sem.full_facet_totals);
    let (base_gaps, base_convs) = (base_resp.epistemic_gaps.len(), base_resp.convergences.len());
    let base_epistemic_receipt = base_resp.epistemic_receipt.clone();
    let base_conforms = base_resp
        .shacl_violations
        .iter()
        .all(|v| v.severity != LO_SH_VIOLATION);

    let base_obj_keys: Option<BTreeSet<ViolationKey>> = if req.caller_scope_actor.is_some() {
        let base_obj = awaken.eval_objective_hard_violations_with_quads(
            &*base_snap,
            epoch_entry,
            &base_req,
            Some(base_quads),
            cancel,
        )?;
        Some(base_obj.into_iter().map(violation_key).collect())
    } else {
        None
    };

    type ClusterGroup = (Vec<String>, BTreeSet<String>, BTreeMap<String, f64>);
    type EvalCandidateOut = (
        String,
        BTreeSet<String>,
        BTreeMap<String, f64>,
        RippleCandidateOutcomeDto,
    );
    let prepared_verify: Option<PreparedRippleVerification> = match &req.verification {
        Some(vspec) => {
            let eq = epoch_entry.map_or(&[][..], |e| e.raw_quads.as_slice());
            let mut verify_buf = Vec::new();
            let verify_base: &[Quad] = if vspec.anti_self_licensing.is_some() {
                borrowed_or_collect(
                    &*base_snap,
                    false,
                    (!include_open_facts).then_some(base_quads),
                    &mut verify_buf,
                )
            } else {
                &[]
            };
            Some(
                prepare_ripple_verification_with_context(vspec, eq, verify_base).map_err(|e| {
                    lo_bad_req(
                        "/verification",
                        "RIPPLE_VERIFICATION_INVALID_INPUT",
                        e.to_string(),
                        "valid ripple verification config",
                    )
                })?,
            )
        }
        None => None,
    };
    let mut groups: BTreeMap<String, ClusterGroup> = BTreeMap::new();
    let mut raw_outcomes = Vec::with_capacity(parsed.len());
    let eval_one = |cid: String,
                    label: Option<String>,
                    adds: Vec<Quad>,
                    deletes: Vec<Quad>|
     -> LoResult<EvalCandidateOut> {
        check_cancel(cancel)?;
        let verify_adds = if prepared_verify.is_some() {
            adds.clone()
        } else {
            Vec::new()
        };
        let cand_quads_owned = if adds.is_empty() && deletes.is_empty() {
            None
        } else {
            Some(build_candidate_quads(base_quads, &adds, &deletes))
        };
        let cand_quads: &[Quad] = cand_quads_owned.as_deref().unwrap_or(base_quads);
        let ov_snap: Arc<dyn LoSnapshotView> = Arc::new(OverlaySnapshotView::new(
            Arc::clone(&base_snap),
            format!("ripple:{cid}"),
            adds,
            &deletes,
            Some(req.cursor),
        ));
        let mut c_req = base_req.clone();
        c_req.ref_target = Some(ov_snap.resolved_ref().clone());
        let c_sem = awaken.awaken_snapshot_with_options(
            &*ov_snap,
            epoch_entry,
            &c_req,
            caller_is_exempt,
            cancel,
            true,
            Some(cand_quads),
            allow_nested_op5_spawn,
        )?;
        let c_resp = c_sem.response;

        let mut shacl_violations = c_resp.shacl_violations;
        if let Some(ref base_ok) = base_obj_keys {
            let scoped_keys: BTreeSet<ViolationKey> = shacl_violations
                .iter()
                .filter(|v| v.severity == LO_SH_VIOLATION)
                .cloned()
                .map(violation_key)
                .collect();
            let cand_obj = awaken.eval_objective_hard_violations_with_quads(
                &*ov_snap,
                epoch_entry,
                &c_req,
                Some(cand_quads),
                cancel,
            )?;
            let mut seen_hidden = BTreeSet::new();
            for v in cand_obj {
                let k = violation_key(v);
                if !base_ok.contains(&k) && !scoped_keys.contains(&k) && seen_hidden.insert(k) {
                    shacl_violations.push(redacted_hidden_violation());
                }
            }
        }
        let mut hard_violation_count = shacl_violations
            .iter()
            .filter(|v| v.severity == LO_SH_VIOLATION)
            .count();
        let mut conforms = hard_violation_count == 0;
        let mut epistemic_receipt =
            derive_ripple_candidate_receipt(&c_resp.epistemic_receipt, &shacl_violations);
        let verification_receipt = if let Some(ref pspec) = prepared_verify {
            let (vr, merged) = evaluate_ripple_candidate_verification_prepared(
                &cid,
                &verify_adds,
                &deletes,
                req.cursor,
                pspec,
                &epistemic_receipt,
            )
            .map_err(|e| {
                lo_bad_req(
                    "/verification",
                    "RIPPLE_VERIFICATION_INVALID_INPUT",
                    e.to_string(),
                    "valid ripple verification config",
                )
            })?;
            if vr.vetoed {
                conforms = false;
                hard_violation_count = hard_violation_count.max(1);
            }
            epistemic_receipt = merged;
            Some(vr)
        } else {
            None
        };

        let (fp, sp, qf) = structural_fingerprint(
            conforms,
            &c_sem.full_signal_predicates,
            c_resp.convergences.iter().map(|c| c.entity_iri.as_str()),
            &c_sem.full_facet_totals,
            c_resp.epistemic_gaps.len(),
        );
        let outcome = RippleCandidateOutcomeDto {
            id: cid,
            label,
            cluster_id: String::new(),
            conforms,
            hard_violation_count,
            shacl_violations,
            added_signal_count: c_sem.full_signal_keys.difference(base_sigs).count(),
            withdrawn_signal_count: base_sigs.difference(&c_sem.full_signal_keys).count(),
            epistemic_gap_delta: c_resp.epistemic_gaps.len() as isize - base_gaps as isize,
            convergence_delta: c_resp.convergences.len() as isize - base_convs as isize,
            facet_deltas: diff_facets(&c_sem.full_facet_totals, base_facets),
            facet_totals: c_sem.full_facet_totals,
            convergences: c_resp.convergences,
            signal_facets: c_resp.signal_facets,
            dual_focus_bridge_count: c_sem.full_bridge_count,
            dormant_node_count: c_sem.full_dormant_node_count,
            epistemic_receipt,
            verification_receipt,
        };
        Ok((fp, sp, qf, outcome))
    };

    let evaluated = if parsed.len() <= 1 {
        parsed
            .into_iter()
            .map(|(cid, label, adds, deletes)| eval_one(cid, label, adds, deletes))
            .collect::<LoResult<Vec<_>>>()?
    } else {
        std::thread::scope(|scope| {
            let handles: Vec<_> = parsed
                .into_iter()
                .map(|(cid, label, adds, deletes)| {
                    let eval_ref = &eval_one;
                    scope.spawn(move || eval_ref(cid, label, adds, deletes))
                })
                .collect();
            let mut out = Vec::with_capacity(handles.len());
            for h in handles {
                let res = h
                    .join()
                    .map_err(|_| LoError::Internal("ripple worker panicked".into()))??;
                out.push(res);
            }
            Ok::<_, LoError>(out)
        })?
    };

    for (fp, sp, qf, outcome) in evaluated {
        groups
            .entry(fp.clone())
            .or_insert_with(|| (Vec::new(), sp, qf))
            .0
            .push(outcome.id.clone());
        raw_outcomes.push((fp, outcome));
    }

    let mut clusters = Vec::with_capacity(groups.len());
    let mut fp_to_cid = BTreeMap::new();
    for (idx, (fp, (cids, sp, qf))) in groups.into_iter().enumerate() {
        let cluster_id = format!("cluster-{}", idx + 1);
        fp_to_cid.insert(fp.clone(), cluster_id.clone());
        clusters.push(RippleClusterDto {
            cluster_id,
            candidate_ids: cids,
            fingerprint_digest: fp,
            signal_predicates: sp.into_iter().collect(),
            quantized_facets: qf,
        });
    }
    let mut candidates: Vec<_> = raw_outcomes
        .into_iter()
        .map(|(fp, mut o)| {
            o.cluster_id = fp_to_cid[&fp].clone();
            o
        })
        .collect();
    if let Some(dim) = req.rank_by.as_deref() {
        let obj = req.preferences.as_ref().and_then(|p| p.dimensions.get(dim));
        candidates.sort_by(|a, b| {
            let (sa, sb) = (
                outcome_dim_score(a, dim, obj),
                outcome_dim_score(b, dim, obj),
            );
            b.conforms
                .cmp(&a.conforms)
                .then_with(|| sb.total_cmp(&sa))
                .then_with(|| a.id.cmp(&b.id))
        });
    }
    let excluded_infeasible_ids = candidates
        .iter()
        .filter(|c| !c.conforms || c.hard_violation_count > 0)
        .map(|c| c.id.clone())
        .collect();
    let (pareto_mode, pareto_frontier) =
        compute_pareto_frontier(&candidates, req.preferences.as_ref(), base_gaps);

    Ok(RippleResponse {
        meta: RippleMetaDto {
            dataset: dataset_name.to_string(),
            base_ref: base_snap.resolved_ref().clone(),
            base_state_generation: base_snap.effective_state_generation(),
            schema_epoch: base_snap.active_epoch(),
            cursor: base_snap.cursor(),
            authority_mode: base_snap.authority_mode(),
            candidate_count: candidates.len(),
            cluster_count: clusters.len(),
        },
        base_conforms,
        base_signal_count: base_sigs.len(),
        base_epistemic_gap_count: base_gaps,
        base_convergence_count: base_convs,
        base_epistemic_receipt,
        pareto_mode,
        excluded_infeasible_ids,
        candidates,
        clusters,
        pareto_frontier,
    })
}
