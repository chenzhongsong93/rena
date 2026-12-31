//! Pass-2 四通道正交反证追捕与 `UNLESS` 条件回执（`T-FINAL-09`）。

use crate::l0_span_index::{extract_tokens_and_ngrams, L0SpanIndex, L0SpanRecord, SpanPolarityCue};
pub use crate::pass2_types::{
    CoverageObservationAxes, Pass2Budget, Pass2Channel, Pass2VerificationReceipt,
    Pass2VerificationRequest, PathRefutationOutcome, PathStatus, ProofPath,
};
use crate::verdict::{
    BudgetTrigger, EpistemicVerdictStatus, ScopeCoverageCredential, UnlessCondition, VerifyError,
};
use std::collections::{BTreeMap, BTreeSet};

struct ReadBudgetTracker {
    ab_limit: usize,
    total_limit: usize,
    distinct_reads: BTreeSet<u64>,
    ab_reads: BTreeSet<u64>,
    cd_reads: BTreeSet<u64>,
    ab_truncated: bool,
    cd_truncated: bool,
}

impl ReadBudgetTracker {
    fn new(budget: &Pass2Budget) -> Self {
        let reserved_cd = budget.min_non_key_quota.min(budget.max_extra_spans);
        let ab_limit = budget.max_extra_spans.saturating_sub(reserved_cd);
        Self {
            ab_limit,
            total_limit: budget.max_extra_spans,
            distinct_reads: BTreeSet::new(),
            ab_reads: BTreeSet::new(),
            cd_reads: BTreeSet::new(),
            ab_truncated: false,
            cd_truncated: false,
        }
    }

    fn try_read_ab(&mut self, span_id: u64) -> bool {
        if self.ab_reads.contains(&span_id) {
            return true;
        }
        if self.distinct_reads.contains(&span_id) {
            self.ab_reads.insert(span_id);
            return true;
        }
        if self.ab_reads.len() >= self.ab_limit || self.distinct_reads.len() >= self.total_limit {
            self.ab_truncated = true;
            return false;
        }
        self.distinct_reads.insert(span_id);
        self.ab_reads.insert(span_id);
        true
    }

    fn try_read_cd(&mut self, span_id: u64) -> bool {
        if self.cd_reads.contains(&span_id) {
            return true;
        }
        if self.distinct_reads.contains(&span_id) {
            self.cd_reads.insert(span_id);
            return true;
        }
        if self.distinct_reads.len() >= self.total_limit {
            self.cd_truncated = true;
            return false;
        }
        self.distinct_reads.insert(span_id);
        self.cd_reads.insert(span_id);
        true
    }
}

fn is_refutation_span(
    span: &L0SpanRecord,
    cues: &BTreeSet<String>,
    lex: &BTreeSet<String>,
) -> bool {
    if matches!(
        span.polarity,
        SpanPolarityCue::Revocation | SpanPolarityCue::Reversal
    ) {
        return true;
    }
    if span.event_tags.iter().any(|tag| cues.contains(tag)) {
        return true;
    }
    span.polarity != SpanPolarityCue::Restoration
        && lex.iter().any(|tok| span.text.contains(tok.as_str()))
}

fn is_restoration_span(span: &L0SpanRecord, res_cues: &BTreeSet<String>) -> bool {
    span.polarity == SpanPolarityCue::Restoration
        || span.event_tags.iter().any(|tag| res_cues.contains(tag))
}

fn has_keyless_anomaly(span: &L0SpanRecord, lex: &BTreeSet<String>) -> bool {
    matches!(
        span.polarity,
        SpanPolarityCue::Revocation | SpanPolarityCue::Reversal
    ) || lex.iter().any(|tok| span.text.contains(tok.as_str()))
}

fn push_channel_hit(
    hits: &mut BTreeMap<Pass2Channel, Vec<u64>>,
    channel: Pass2Channel,
    span_id: u64,
) {
    let list = hits.entry(channel).or_default();
    if !list.contains(&span_id) {
        list.push(span_id);
    }
}

/// 执行 Pass-2 四通道正交反证追捕与诚实判定
pub fn verify_refutation_frontier(
    index: &L0SpanIndex,
    request: &Pass2VerificationRequest,
) -> Result<Pass2VerificationReceipt, VerifyError> {
    if request.disjunctive_paths.is_empty() {
        return Err(VerifyError::InvalidInput {
            pointer: "request.disjunctive_paths".to_string(),
            message: "at least one disjunctive proof path is required".to_string(),
        });
    }
    if request.budget.max_recursion_depth == 0 || request.budget.max_extra_spans == 0 {
        return Err(VerifyError::InvalidInput {
            pointer: "request.budget".to_string(),
            message: "max_extra_spans and max_recursion_depth must be positive".to_string(),
        });
    }

    let mut tracker = ReadBudgetTracker::new(&request.budget);
    let mut channel_hits: BTreeMap<Pass2Channel, Vec<u64>> = BTreeMap::new();
    let mut outcomes = Vec::with_capacity(request.disjunctive_paths.len());
    let mut rounds_used = 1usize;
    let mut hit_depth_truncation = false;
    let mut unless_conditions: Vec<UnlessCondition> = Vec::new();
    let corpus_empty = index.is_empty();
    if corpus_empty {
        unless_conditions.push(UnlessCondition {
            condition_id: "empty_span_corpus".to_string(),
            description: "L0 原文跨度语料为空，缺乏正向/反证观测依据".to_string(),
            distinguishing_field: Some("spans".to_string()),
        });
    }

    for path in &request.disjunctive_paths {
        let ref_cues = path.effective_refutation_cues();
        let res_cues = path.effective_restoration_cues();
        let lex = path.effective_lexical_anomalies();

        let mut search_keys = path.target_entities.clone();
        let mut authorized_aliases = BTreeSet::new();
        for ent in &path.target_entities {
            let aliases = index.authorized_aliases_for(ent, &request.auth);
            authorized_aliases.extend(aliases.iter().cloned());
            search_keys.extend(aliases);
        }

        let mut supporting_spans = BTreeSet::new();
        let mut ref_candidates = BTreeSet::new();
        let mut res_candidates = BTreeSet::new();

        // 通道 A：精确键（及授权别名）× 反证线索
        for key in &search_keys {
            for cue in &ref_cues {
                for sid in index.lookup_entity_event(key, cue, &request.auth) {
                    if !tracker.try_read_ab(sid) {
                        continue;
                    }
                    push_channel_hit(&mut channel_hits, Pass2Channel::ChannelAExactKey, sid);
                    ref_candidates.insert(sid);
                }
            }
        }

        // 通道 B：实体（及授权别名）极性无关全生命周期捞回
        for key in &search_keys {
            for sid in index.lookup_entity_all(key, &request.auth) {
                if !tracker.try_read_ab(sid) {
                    continue;
                }
                if let Some(span) = index.get_span(sid, &request.auth) {
                    if is_restoration_span(span, &res_cues) {
                        push_channel_hit(
                            &mut channel_hits,
                            Pass2Channel::ChannelBFullLifecycle,
                            sid,
                        );
                        res_candidates.insert(sid);
                    } else if is_refutation_span(span, &ref_cues, &lex) {
                        push_channel_hit(
                            &mut channel_hits,
                            Pass2Channel::ChannelBFullLifecycle,
                            sid,
                        );
                        ref_candidates.insert(sid);
                    } else {
                        supporting_spans.insert(sid);
                    }
                }
            }
        }

        // 通道 C：无键异动与邻域召回（独占预留非实体键配额）
        let mut neighbor_pool = BTreeSet::new();
        for handler in &path.handlers {
            neighbor_pool.extend(index.lookup_by_handler(handler, &request.auth));
        }
        for tw in &path.time_windows {
            neighbor_pool.extend(index.lookup_by_time_window(tw, &request.auth));
        }
        for desc in &path.descriptors {
            neighbor_pool.extend(index.lookup_by_descriptor(desc, &request.auth));
        }
        for alias in &authorized_aliases {
            for gram in extract_tokens_and_ngrams(alias) {
                neighbor_pool.extend(index.lookup_by_ngram(&gram, &request.auth));
            }
        }

        let mut keyless_cues = BTreeSet::new();
        for sid in neighbor_pool {
            if let Some(span) = index.get_span(sid, &request.auth) {
                let shares_exact_key = span.entity_keys.iter().any(|k| search_keys.contains(k));
                if !shares_exact_key && has_keyless_anomaly(span, &lex) {
                    if !tracker.try_read_cd(sid) {
                        continue;
                    }
                    push_channel_hit(
                        &mut channel_hits,
                        Pass2Channel::ChannelCKeylessNeighbor,
                        sid,
                    );
                    keyless_cues.insert(sid);
                    unless_conditions.push(UnlessCondition {
                        condition_id: format!("keyless_span_{sid}"),
                        description: format!(
                            "无键邻域跨度 span:{sid} 含异动线索（需核实是否指向 {:?}）",
                            path.target_entities
                        ),
                        distinguishing_field: Some(format!("span:{sid}:entity_resolution")),
                    });
                }
            }
        }

        // Round 2 递归核查：处理「撤销后又恢复」
        let mut active_refs = Vec::new();
        let mut restorations = Vec::new();
        if !ref_candidates.is_empty() {
            if request.budget.max_recursion_depth < 2 {
                hit_depth_truncation = true;
            } else {
                rounds_used = rounds_used.max(2);
                let max_res_pos = res_candidates
                    .iter()
                    .filter_map(|&sid| {
                        index
                            .get_span(sid, &request.auth)
                            .map(|s| (s.cursor, s.span_id))
                    })
                    .max();
                for &sid in &ref_candidates {
                    if let Some(span) = index.get_span(sid, &request.auth) {
                        let rev_pos = (span.cursor, span.span_id);
                        if max_res_pos.is_some_and(|rp| rp > rev_pos) {
                            continue;
                        }
                        active_refs.push(sid);
                    }
                }
                restorations.extend(res_candidates.iter().copied());
            }
        }

        let status = if !active_refs.is_empty() {
            PathStatus::RefutedActive
        } else if !keyless_cues.is_empty() {
            PathStatus::ConditionallyOpen
        } else if !ref_candidates.is_empty() && !restorations.is_empty() {
            PathStatus::RestoredAfterRevocation
        } else {
            PathStatus::SurvivedCertified
        };

        outcomes.push(PathRefutationOutcome {
            path_id: path.path_id.clone(),
            status,
            supporting_evidence_spans: supporting_spans.into_iter().collect(),
            active_refutation_spans: active_refs,
            restoration_spans: restorations,
            keyless_cue_spans: keyless_cues.into_iter().collect(),
        });
    }

    // 通道 D：在受限调用方授权内暴露未解析/低置信跨度
    let mut unresolved_zones = Vec::new();
    for sid in index.lookup_unresolved(&request.auth) {
        if !tracker.try_read_cd(sid) {
            continue;
        }
        push_channel_hit(
            &mut channel_hits,
            Pass2Channel::ChannelDUnresolvedExposure,
            sid,
        );
        if let Some(span) = index.get_span(sid, &request.auth) {
            let label = format!("unresolved_span:{sid}@{}", span.auth_scope);
            unresolved_zones.push(label.clone());
            unless_conditions.push(UnlessCondition {
                condition_id: format!("unresolved_span_{sid}"),
                description: format!("授权域内存在低置信/未解析跨度 {label}"),
                distinguishing_field: Some(format!("span:{sid}:disambiguation")),
            });
        }
    }

    for (cid, desc) in request.coverage_axes.missing_descriptions() {
        unless_conditions.push(UnlessCondition {
            condition_id: cid,
            description: desc,
            distinguishing_field: Some("coverage_axes".to_string()),
        });
    }

    let truncation_reason = if hit_depth_truncation {
        Some("max_recursion_depth_exceeded_for_restore_check".to_string())
    } else if tracker.ab_truncated && tracker.cd_truncated {
        Some("ab_and_cd_span_budgets_reached".to_string())
    } else if tracker.ab_truncated {
        Some("ab_key_quota_exhausted_non_key_reserved_intact".to_string())
    } else if tracker.cd_truncated {
        Some("cd_non_key_budget_reached".to_string())
    } else {
        None
    };

    let any_survived = outcomes.iter().any(|o| {
        matches!(
            o.status,
            PathStatus::SurvivedCertified | PathStatus::RestoredAfterRevocation
        )
    });
    let any_open = outcomes
        .iter()
        .any(|o| o.status == PathStatus::ConditionallyOpen);
    let all_refuted = outcomes
        .iter()
        .all(|o| o.status == PathStatus::RefutedActive);

    let verdict = if hit_depth_truncation {
        EpistemicVerdictStatus::TruncatedBudget {
            trigger: BudgetTrigger::MaxPass2Depth,
            consumed: 1,
            limit: request.budget.max_recursion_depth as u64,
            remaining_work: 1,
        }
    } else if all_refuted && !any_open {
        let details: Vec<String> = outcomes
            .iter()
            .map(|o| {
                format!(
                    "path={} refuted_spans={:?}",
                    o.path_id, o.active_refutation_spans
                )
            })
            .collect();
        EpistemicVerdictStatus::RefutedOrInconsistent {
            reason_code: if request.coverage_axes.all_complete() && !tracker.ab_truncated {
                "REFUTED_IN_K".to_string()
            } else {
                "REFUTED_BY_PASS2".to_string()
            },
            details,
        }
    } else if !corpus_empty
        && any_survived
        && !any_open
        && unresolved_zones.is_empty()
        && request.coverage_axes.all_complete()
        && !tracker.ab_truncated
        && !tracker.cd_truncated
    {
        EpistemicVerdictStatus::CertifiedInK
    } else {
        if let Some(tr) = &truncation_reason {
            unless_conditions.push(UnlessCondition {
                condition_id: "budget_truncation".to_string(),
                description: format!("核查受预算限制未穷尽: {tr}"),
                distinguishing_field: Some("pass2_budget".to_string()),
            });
        }
        let mut notes: Vec<String> = truncation_reason.iter().cloned().collect();
        if corpus_empty {
            notes.push("empty_span_corpus".to_string());
        }
        EpistemicVerdictStatus::ConditionallySupported {
            unless_conditions: unless_conditions.clone(),
            if_observed: outcomes.iter().map(|o| o.path_id.clone()).collect(),
            covered_scope: ScopeCoverageCredential {
                closure_complete: !corpus_empty
                    && request.coverage_axes.closure_credential_present
                    && unresolved_zones.is_empty(),
                covered_sources: request.covered_sources.clone(),
                covered_predicates: request.covered_predicates.clone(),
                valid_from_cursor: 0,
                valid_until_cursor: Some(request.auth.max_cursor),
                notes,
            },
        }
    };

    let lowest_cost_next_check = unless_conditions
        .first()
        .map(|u| format!("inspect:{}", u.condition_id));

    Ok(Pass2VerificationReceipt {
        claim_id: request.claim_id.clone(),
        verdict,
        path_outcomes: outcomes,
        channel_hits,
        read_span_count: tracker.distinct_reads.len(),
        key_channel_read_count: tracker.ab_reads.len(),
        non_key_channel_read_count: tracker.cd_reads.len(),
        truncation_reason,
        unresolved_zones,
        lowest_cost_next_check,
        recursion_rounds_used: rounds_used,
    })
}
